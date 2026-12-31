//! Branches archived by hand (mf-nrbh): `mf archive <branch> -m <why>`, exact restore, the
//! `--in-main` and `--replaced` lists, and cleanup of queue, CI, asks and reviews that belonged
//! to the archived branch name.

use super::*;
use crate::base::Error;
use crate::config::{Principal, Role};
use crate::forge::Forge;
use crate::git;
use crate::refs::{BareRefs, Refs};
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// Move a branch archived by hand to `refs/mf/archived/<name>/<sha12>`, compare-and-swap. A
/// branch pushed past `sha` is left alone. If a previous run left both refs, the branch is removed
/// and the archive ref kept.
#[cfg(test)]
pub fn archive_branch(refs: &dyn Refs, full_ref: &str, sha: &str) -> Result<Option<String>> {
    match archive_branch_detailed(refs, full_ref, sha)? {
        super::MoveOutcome::Moved(a) => Ok(Some(a)),
        super::MoveOutcome::NotMoved => Ok(None),
        super::MoveOutcome::DeleteFailed(e) | super::MoveOutcome::BranchUnreadable(e) => Err(e),
    }
}

/// Split `<branch>[@<sha12>]`; only a 12-hex suffix is a version selector.
pub fn split_spec(spec: &str) -> (&str, Option<&str>) {
    if let Some((branch, sha)) = spec.rsplit_once('@')
        && sha.len() == 12
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return (branch, Some(sha));
    }
    (spec, None)
}

/// Choose the archived version to restore from the manual archive refs. Ambiguous without `want`
/// (more than one version) is refused, naming every version.
pub fn select_restore<'a>(versions: &'a [ArchivedVersion], want: Option<&str>) -> Result<&'a ArchivedVersion> {
    let manual: Vec<&ArchivedVersion> = versions.iter().filter(|v| v.manual).collect();
    if manual.is_empty() {
        anyhow::bail!("no archived branch to restore");
    }
    if let Some(want) = want {
        let mut hit: Vec<&ArchivedVersion> = manual.iter().copied().filter(|v| v.sha.starts_with(&want.to_ascii_lowercase())).collect();
        hit.sort_by(|a, b| a.archive_ref.cmp(&b.archive_ref));
        match hit.as_slice() {
            [one] => Ok(one),
            [] => anyhow::bail!("no archived version {want} of this branch; versions: {}", manual.iter().map(|v| &v.sha[..12.min(v.sha.len())]).collect::<Vec<_>>().join(", ")),
            _ => anyhow::bail!("{want} names more than one archived version: {}", hit.iter().map(|v| &v.sha[..12.min(v.sha.len())]).collect::<Vec<_>>().join(", ")),
        }
    } else if manual.len() == 1 {
        Ok(manual[0])
    } else {
        anyhow::bail!(
            "this branch has {} archived versions; choose one with @<sha12>: {}",
            manual.len(),
            manual.iter().map(|v| format!("{}@{}", v.archive_ref.split('/').rev().nth(1).unwrap_or("?"), &v.sha[..12.min(v.sha.len())])).collect::<Vec<_>>().join(", ")
        )
    }
}

/// The result of restoring one archived version to its branch.
#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    pub sha: String,
    pub archive_ref: String,
    /// The branch already existed at `sha` (an interrupted restore or a branch at the same commit);
    /// only the archive ref was removed.
    pub branch_existed: bool,
}

/// Restore one archived version exactly: create `full_ref` at `sha`, then delete its archive ref.
/// Refuses when a branch of that name exists at another commit. If both exist at the same commit
/// (for example after a crash between the two steps), it completes the restore.
pub fn restore_archived(refs: &dyn Refs, full_ref: &str, version: &ArchivedVersion) -> Result<Restored> {
    if !version.manual {
        anyhow::bail!("{} is a merged branch's archive, not a branch archived by hand", version.archive_ref);
    }
    let sha = version.sha.as_str();
    match refs.resolve(full_ref)? {
        Some(existing) if existing != sha => {
            anyhow::bail!(
                "{} exists at {}; refusing to overwrite it with archived {} ({})",
                full_ref.trim_start_matches("refs/heads/"),
                &existing[..12.min(existing.len())],
                &sha[..12.min(sha.len())],
                version.archive_ref
            );
        }
        Some(_) => {
            remove_archive_keeping_branch(refs, full_ref, &version.archive_ref, sha, "mf archive: finish restoring the branch")?;
            return Ok(Restored { sha: sha.to_string(), archive_ref: version.archive_ref.clone(), branch_existed: true });
        }
        None => {}
    }
    refs.swap(full_ref, Some(sha), Some(git::ZERO), "mf archive: restore the branch")?;
    if let Err(e) = remove_archive_keeping_branch(refs, full_ref, &version.archive_ref, sha, "mf archive: remove the restored archive") {
        return Err(e).with_context(|| format!("{} was not restored cleanly; run restore again to finish", full_ref.trim_start_matches("refs/heads/")));
    }
    Ok(Restored { sha: sha.to_string(), archive_ref: version.archive_ref.clone(), branch_existed: false })
}

fn push_pattern_allows(p: &Principal, name: &str) -> bool {
    p.push.as_ref().is_none_or(|pats| pats.iter().any(|pat| crate::config::push_matches(pat, name)))
}

/// Whether `p` may push `full_ref`: writable, not a runner, and within its branch patterns if it
/// has them. Restore asks exactly this right.
fn may_push_branch(p: &Principal, full_ref: &str) -> bool {
    let Some(name) = full_ref.strip_prefix("refs/heads/") else { return false };
    !p.read_only && p.role != Role::Reader && p.runner_profile().is_none() && !name.is_empty() && full_ref != MAIN && push_pattern_allows(p, name)
}

/// Whether `p` may archive `full_ref`: a maintainer, admin or owner who may push it; or a
/// developer token for its own branch (whose last pusher actor is `p.actor()`), still within its
/// push scope.
fn may_archive_branch(forge: &Forge, p: &Principal, repo_name: &str, full_ref: &str) -> Result<bool, Error> {
    if !may_push_branch(p, full_ref) {
        return Ok(false);
    }
    if !p.no_merge {
        return Ok(true);
    }
    let owner = crate::store::branch_owner(&crate::store::open(&forge.root.dir)?, repo_name, full_ref)?;
    Ok(owner.as_deref() == Some(p.actor().as_str()))
}

fn caller_fields(details: &mut serde_json::Value) {
    if let Some(c) = crate::caller::current() {
        details["caller"] = json!(c.principal);
        if let Some(s) = c.session {
            details["caller_session"] = json!(s);
        }
    }
}

/// A cleanup step can fail after the branch has already moved and been audited. Remember what
/// is left in mf.db so a second `mf archive` or the next queue pass finishes it. The row is
/// written before the move, names the commit, and records enough of what existed at that moment
/// (highest queue/spool ids and the old callers) to leave anything that came after untouched.
fn pending_cleanup_table(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_cleanup_pending (
            repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL DEFAULT '',
            why TEXT NOT NULL, actor TEXT NOT NULL, at TEXT NOT NULL,
            queue_max_id INTEGER NOT NULL DEFAULT 0, spool_max_id INTEGER NOT NULL DEFAULT 0,
            old_callers TEXT NOT NULL DEFAULT '[]', failure TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (repo, git_ref)
        )",
    )?;
    for (col, ty) in [
        ("sha", "TEXT NOT NULL DEFAULT ''"),
        ("queue_max_id", "INTEGER NOT NULL DEFAULT 0"),
        ("spool_max_id", "INTEGER NOT NULL DEFAULT 0"),
        ("old_callers", "TEXT NOT NULL DEFAULT '[]'"),
        ("failure", "TEXT NOT NULL DEFAULT ''"),
        ("operation_id", "TEXT NOT NULL DEFAULT ''"),
    ] {
        crate::store::add_column(c, "archive_cleanup_pending", col, ty)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PendingCleanup {
    repo: String,
    git_ref: String,
    sha: String,
    why: String,
    actor: String,
    at: String,
    queue_max_id: i64,
    spool_max_id: i64,
    old_callers: String,
    operation_id: String,
}

fn table_exists(c: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))
}

fn max_id_if_table(c: &rusqlite::Connection, table: &str) -> rusqlite::Result<i64> {
    if table_exists(c, table)? {
        c.query_row(&format!("SELECT COALESCE(MAX(id), 0) FROM {table}"), [], |r| r.get(0))
    } else {
        Ok(0)
    }
}

fn old_callers(c: &rusqlite::Connection, repo: &str, git_ref: &str) -> rusqlite::Result<String> {
    if !table_exists(c, "branch_callers")? {
        return Ok("[]".into());
    }
    let mut st = c.prepare("SELECT role, principal, session, at FROM branch_callers WHERE repo = ?1 AND git_ref = ?2")?;
    let rows: Vec<serde_json::Value> = st
        .query_map(rusqlite::params![repo, git_ref], |r| {
            Ok(json!({
                "role": r.get::<_, String>(0)?,
                "principal": r.get::<_, String>(1)?,
                "session": r.get::<_, Option<String>>(2)?,
                "at": r.get::<_, String>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into()))
}

fn mark_cleanup_pending(forge: &Forge, repo: &str, git_ref: &str, sha: &str, why: &str, actor: &str) -> Result<PendingCleanup> {
    let c = crate::store::open(&forge.root.dir)?;
    pending_cleanup_table(&c)?;
    let row = PendingCleanup {
        repo: repo.to_string(),
        git_ref: git_ref.to_string(),
        sha: sha.to_string(),
        why: why.to_string(),
        actor: actor.to_string(),
        at: crate::base::now(),
        queue_max_id: max_id_if_table(&c, "merge_queue")?,
        spool_max_id: max_id_if_table(&c, "spool")?,
        old_callers: old_callers(&c, repo, git_ref)?,
        operation_id: c.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?,
    };
    c.execute(
        "INSERT INTO archive_cleanup_pending
           (repo, git_ref, sha, why, actor, at, queue_max_id, spool_max_id, old_callers, failure, operation_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10)
         ON CONFLICT(repo, git_ref) DO UPDATE SET
           sha = excluded.sha, why = excluded.why, actor = excluded.actor, at = excluded.at,
           queue_max_id = excluded.queue_max_id, spool_max_id = excluded.spool_max_id,
           old_callers = excluded.old_callers, failure = '', operation_id = excluded.operation_id",
        rusqlite::params![row.repo, row.git_ref, row.sha, row.why, row.actor, row.at, row.queue_max_id, row.spool_max_id, row.old_callers, row.operation_id],
    )?;
    Ok(row)
}

fn pending_cleanup_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingCleanup> {
    Ok(PendingCleanup {
        repo: r.get(0)?,
        git_ref: r.get(1)?,
        sha: r.get(2)?,
        why: r.get(3)?,
        actor: r.get(4)?,
        at: r.get(5)?,
        queue_max_id: r.get(6)?,
        spool_max_id: r.get(7)?,
        old_callers: r.get(8)?,
        operation_id: r.get(9)?,
    })
}

fn pending_cleanup_rows(forge: &Forge, repo: &str, git_ref: &str) -> Result<Vec<PendingCleanup>> {
    let c = crate::store::open(&forge.root.dir)?;
    if !table_exists(&c, "archive_cleanup_pending")? {
        return Ok(vec![]);
    }
    pending_cleanup_table(&c)?;
    let mut st = c.prepare("SELECT repo, git_ref, sha, why, actor, at, queue_max_id, spool_max_id, old_callers, operation_id FROM archive_cleanup_pending WHERE repo = ?1 AND git_ref = ?2")?;
    let rows = st.query_map(rusqlite::params![repo, git_ref], pending_cleanup_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
fn pending_cleanup(forge: &Forge, repo: &str, git_ref: &str) -> Result<Option<(String, String)>> {
    let c = crate::store::open(&forge.root.dir)?;
    pending_cleanup_table(&c)?;
    let mut st = c.prepare("SELECT why, actor FROM archive_cleanup_pending WHERE repo = ?1 AND git_ref = ?2")?;
    let mut rows = st.query_map(rusqlite::params![repo, git_ref], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.next().transpose()?)
}

fn clear_cleanup_pending(forge: &Forge, repo: &str, git_ref: &str) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    pending_cleanup_table(&c)?;
    c.execute("DELETE FROM archive_cleanup_pending WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, git_ref])?;
    Ok(())
}

fn record_cleanup_failure(forge: &Forge, repo: &str, git_ref: &str, failures: &[String]) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    pending_cleanup_table(&c)?;
    c.execute(
        "UPDATE archive_cleanup_pending SET failure = ?3 WHERE repo = ?1 AND git_ref = ?2",
        rusqlite::params![repo, git_ref, failures.join("; ")],
    )?;
    Ok(())
}

/// Keep the uncertainty visible both to this caller and to anyone blocked by the pending row.
fn unreadable_archive_failure(forge: &Forge, repo: &str, full: &str, error: &anyhow::Error) -> Error {
    let mut reason = format!("{error:#}; the archive and pending cleanup were kept so neither is lost, retry the archive or wait for the queue pass");
    if let Err(e) = record_cleanup_failure(forge, repo, full, std::slice::from_ref(&reason)) {
        eprintln!("mf: {repo}: recording pending cleanup failure for {full}: {e:#}");
        reason.push_str(&format!("; recording the pending failure also failed: {e:#}"));
    }
    Error::Refused(json!({ "error": reason }))
}

/// Before finishing a pending cleanup whose branch really moved, make sure the audit log has its
/// `branch_archived` line: a stop between the move and the audit, or a branch unreadable after a
/// failed delete, leaves the pending row without one. The line uses the pending row's actor, time
/// and reason, and is never written twice for the same archive.
fn ensure_archive_audit(repo: &Path, row: &PendingCleanup) -> Result<Option<serde_json::Value>> {
    ensure_archive_audit_on_pass(repo, row, false)
}

fn ensure_archive_audit_on_pass(repo: &Path, row: &PendingCleanup, queue_pass: bool) -> Result<Option<serde_json::Value>> {
    let Some(archive_ref) = archived_ref(&row.git_ref, &row.sha) else { return Ok(None) };
    if git::resolve(repo, &archive_ref)? != Some(row.sha.clone()) {
        return Ok(None);
    }
    let log = crate::audit_map::read_saying(repo, "archive")?;
    // A line of an earlier archive at the same commit is not this archive's line: only a
    // branch_archived after the last branch_restored for this ref and archive ref counts. Log
    // order decides, not clocks (two archives in one second share a timestamp).
    let mut present = false;
    for v in log.text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()) {
        match v["event"].as_str() {
            Some("branch_archived")
                if v["ref"].as_str() == Some(row.git_ref.as_str())
                    && v["sha"].as_str() == Some(row.sha.as_str())
                    && v["archived"].as_str() == Some(archive_ref.as_str())
                    && (row.operation_id.is_empty() || v["operation_id"].as_str() == Some(row.operation_id.as_str())) =>
            {
                present = true;
            }
            Some("branch_restored")
                if v["ref"].as_str() == Some(row.git_ref.as_str())
                    && v["archived"].as_str() == Some(archive_ref.as_str()) =>
            {
                present = false;
            }
            _ => {}
        }
    }
    if present {
        return Ok(None);
    }
    let details = json!({ "ref": row.git_ref, "sha": row.sha, "archived": archive_ref, "why": row.why, "operation_id": row.operation_id });
    let line = if queue_pass {
        // The global queue lock is held: let a later pass retry rather than keep other repos waiting.
        crate::audit::append_as_with_tries(repo, &row.actor, &row.at, "branch_archived", details, 3)?
    } else {
        crate::audit::append_as(repo, &row.actor, &row.at, "branch_archived", details)?
    };
    Ok(Some(line))
}

/// Whether a push of `git_ref` must wait for an unfinished archive cleanup. A read only: names
/// without a row return None at once.
pub(crate) fn pending_cleanup_blocking_push(root: &Path, repo: &str, git_ref: &str) -> Option<String> {
    let path = root.join(crate::store::FILE);
    if !path.is_file() {
        return None;
    }
    let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    if !table_exists(&c, "archive_cleanup_pending").ok()? {
        return None;
    }
    use rusqlite::OptionalExtension;
    let with_failure: rusqlite::Result<Option<(String, String)>> = c
        .query_row("SELECT why, failure FROM archive_cleanup_pending WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, git_ref], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional();
    match with_failure {
        Ok(row) => row.map(|(why, failure)| if failure.is_empty() { why } else { format!("{failure} (archived for: {why})") }),
        // A pending row from before the failure column existed still blocks the push.
        Err(_) => c
            .query_row("SELECT why FROM archive_cleanup_pending WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, git_ref], |r| r.get(0))
            .optional()
            .ok()
            .flatten(),
    }
}

/// Test seam: make the named cleanup step fail once, to exercise half-finished cleanup.
#[cfg(test)]
pub(crate) static FAIL_CLEANUP_STEP: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

/// Test seam: make the named cleanup step keep failing, to exercise a lasting cleanup failure.
#[cfg(test)]
pub(crate) static FAIL_CLEANUP_STEP_ALWAYS: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

/// Test seam: run an action between `--in-main --yes`'s fresh check and the archive taking its
/// lock, such as a push racing the archive.
#[cfg(test)]
pub(crate) static BEFORE_ARCHIVE: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

fn before_archive() {
    #[cfg(test)]
    if let Some(f) = BEFORE_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        f();
    }
}

/// Whether a branch listed for `--in-main --yes` is now queued, has an open review, or has open
/// threads. Read under the archive lock just before the move, so a request arriving while the
/// list ran wins and the branch is skipped with this reason.
fn in_main_now_blocked(forge: &Forge, repo_name: &str, repo: &Path, full: &str) -> Result<Option<&'static str>> {
    if crate::merge_queue::queued_refs_checked(&forge.root, repo_name)?.contains(full) {
        return Ok(Some("is queued now"));
    }
    if let Some(reviews) = crate::review::if_migrated(repo)? {
        for (_, _, d) in reviews {
            if d.branch.as_deref() == Some(full) && d.closed.is_none() {
                return Ok(Some(if d.threads_open > 0 { "has open review threads now" } else { "has an open review now" }));
            }
        }
    }
    Ok(None)
}

/// Test seam: stop one archive at a named point, as a killed mf would ("before-move",
/// "before-audit", "before-cleanup").
#[cfg(test)]
pub(crate) static STOP_ARCHIVE: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

/// Test seam: run an action after the branch moved, the write lock is released and before cleanup.
#[cfg(test)]
pub(crate) static BEFORE_CLEANUP: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn stop_archive(at: &'static str) -> Result<()> {
    let mut g = STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner());
    if *g == Some(at) {
        *g = None;
        anyhow::bail!("stopped at {at}");
    }
    Ok(())
}

#[cfg(not(test))]
fn stop_archive(_at: &'static str) -> Result<()> {
    Ok(())
}

fn before_cleanup() {
    #[cfg(test)]
    if let Some(f) = BEFORE_CLEANUP.lock().unwrap_or_else(|e| e.into_inner()).take() {
        f();
    }
}

#[cfg(not(test))]
fn fail_cleanup_step(_step: &str) -> Result<()> {
    Ok(())
}

#[cfg(test)]
fn fail_cleanup_step(step: &str) -> Result<()> {
    if FAIL_CLEANUP_STEP_ALWAYS.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(step) {
        anyhow::bail!("injected persistent failure in {step}");
    }
    let mut g = FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_deref() == Some(step) {
        *g = None;
        anyhow::bail!("injected failure in {step}");
    }
    Ok(())
}

/// Run every cleanup step for a branch already moved out of `refs/heads/`, even when one fails.
/// The caller must not hold `Forge.write`: cancelling a live run wakes it, and its wake may write
/// its CI note under `Forge.write`. The rest of the cleanup runs under that lock.
/// `live_head` is Some when a new branch of that name appeared while cleanup was pending: then
/// only what belonged to the archived commit (queue ids up to the snapshot, that commit's waits
/// and asks, a review with no verdict on the live head) is touched.
/// Returns the number of live CI runs cancelled and the failures (also logged).
fn cleanup_archived(forge: &Forge, repo_name: &str, repo: &Path, row: &PendingCleanup, live_head: Option<&str>) -> (usize, Vec<String>) {
    let full = row.git_ref.as_str();
    let why = row.why.as_str();
    let cancelled = match live_head {
        Some(_) => crate::ci_drain::cancel_branch_except(forge, repo_name, full, &format!("archived: {why}"), live_head),
        None => crate::ci_drain::cancel_branch(forge, repo_name, full, &format!("archived: {why}")),
    };
    let _w = forge.write.lock().unwrap_or_else(|e| e.into_inner());
    let mut failures = vec![];
    let scope = live_head.map(|_| crate::merge_queue::ForgetScope {
        sha: row.sha.as_str(),
        queue_max_id: row.queue_max_id,
        spool_max_id: row.spool_max_id,
        old_callers: row.old_callers.as_str(),
    });
    if let Err(e) = fail_cleanup_step("queue").and_then(|_| {
        if let Some(scope) = &scope {
            crate::merge_queue::forget_archived_scoped(forge, repo_name, full, why, scope)
        } else {
            crate::merge_queue::forget_archived(forge, repo_name, full, why)
        }
    }) {
        failures.push(format!("removing it from the queue: {e:#}"));
    }
    if let Err(e) = fail_cleanup_step("asks").and_then(|_| {
        if live_head.is_some() {
            crate::merge_asks::end_archived_scoped(&forge.root, repo_name, full, Some(row.sha.as_str()), &format!("the branch was archived: {why}"))
        } else {
            crate::merge_asks::end_archived(&forge.root, repo_name, full, &format!("the branch was archived: {why}"))
        }
    }) {
        failures.push(format!("ending its passkey asks: {e:#}"));
    }
    if let Err(e) = fail_cleanup_step("review").and_then(|_| {
        if live_head.is_some() {
            crate::review::close_archived_keeping(repo, full, &row.actor, live_head)
        } else {
            crate::review::close_archived(repo, full, &row.actor)
        }
    }) {
        failures.push(format!("closing its review: {e:#}"));
    }
    for f in &failures {
        eprintln!("mf: {repo_name}: archiving {full}: {f}");
    }
    (cancelled, failures)
}

/// Finish pending rows for one branch (FILE held by the caller, no Forge.write held). Rows whose
/// branch still stands at the archived commit mean nothing moved and are dropped without cleanup.
fn finish_rows_locked(forge: &Forge, repo_name: &str, repo: &Path, full: &str, rows: &[PendingCleanup], queue_pass: bool) -> Result<()> {
    let mut failures = vec![];
    for row in rows {
        let live = match git::resolve(repo, full) {
            Ok(v) => v,
            Err(e) => {
                let f = format!("reading {full}: {e:#}");
                if let Err(rec) = record_cleanup_failure(forge, repo_name, full, std::slice::from_ref(&f)) {
                    eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
                }
                failures.push(f);
                continue;
            }
        };
        if live.as_deref() == Some(row.sha.as_str()) {
            clear_cleanup_pending(forge, repo_name, full)?;
            continue;
        }
        if let Err(e) = ensure_archive_audit_on_pass(repo, row, queue_pass) {
            let f = format!("recording the archive audit: {e:#}");
            if let Err(rec) = record_cleanup_failure(forge, repo_name, full, std::slice::from_ref(&f)) {
                eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
            }
            failures.push(f);
            continue;
        }
        let (_, row_failures) = cleanup_archived(forge, repo_name, repo, row, live.as_deref());
        if row_failures.is_empty() {
            clear_cleanup_pending(forge, repo_name, full)?;
        } else {
            if let Err(rec) = record_cleanup_failure(forge, repo_name, full, &row_failures) {
                eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
            }
            failures.extend(row_failures);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", failures.join("; "))
    }
}

/// Finish a pending cleanup for `full` with FILE already held by the caller (restore and queue
/// add hold it). Takes Forge.write itself, so the caller must not hold that.
pub(crate) fn finish_pending_cleanup_for_locked(forge: &Forge, repo_name: &str, full: &str) -> Result<()> {
    let rows = pending_cleanup_rows(forge, repo_name, full)?;
    if rows.is_empty() {
        return Ok(());
    }
    let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    finish_rows_locked(forge, repo_name, &repo, full, &rows, false)
}

/// Finish a pending cleanup for `full` before a new push's review, queue entry or restore, taking
/// the queue's lock only when there is a row.
pub(crate) fn finish_pending_cleanup_for(forge: &Forge, repo_name: &str, full: &str) -> Result<()> {
    if pending_cleanup_rows(forge, repo_name, full)?.is_empty() {
        return Ok(());
    }
    let _q = crate::merge_queue::archive_lock()?;
    finish_pending_cleanup_for_locked(forge, repo_name, full)
}

/// Finish any archive cleanup left half done by a failed step or an interrupted run: called by
/// the queue's own pass (which already holds FILE).
pub(crate) fn finish_pending_cleanups(forge: &Forge) -> Result<()> {
    let c = crate::store::open(&forge.root.dir)?;
    if !table_exists(&c, "archive_cleanup_pending")? {
        return Ok(());
    }
    pending_cleanup_table(&c)?;
    let rows: Vec<PendingCleanup> = {
        let mut st = c.prepare("SELECT repo, git_ref, sha, why, actor, at, queue_max_id, spool_max_id, old_callers, operation_id FROM archive_cleanup_pending")?;
        st.query_map([], pending_cleanup_from_row)?.collect::<rusqlite::Result<_>>()?
    };
    drop(c);
    for row in rows {
        let repo = match forge.repo(&row.repo) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("mf archive: finishing cleanup of {} {}: {e:?}", row.repo, row.git_ref);
                continue;
            }
        };
        if let Err(e) = finish_rows_locked(forge, &row.repo, &repo, &row.git_ref, std::slice::from_ref(&row), true) {
            eprintln!("mf archive: finishing cleanup of {} {}: {e:#}", row.repo, row.git_ref);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn archive_manual_result(
    repo_name: &str,
    full: &str,
    sha: &str,
    archived: &str,
    why: &str,
    cancelled: usize,
    failures: Vec<String>,
    audit: serde_json::Value,
    already_archived: bool,
) -> serde_json::Value {
    let mut v = json!({
        "repo": repo_name, "ref": full, "sha": sha, "archived": archived, "why": why,
        "ci_cancelled": cancelled, "audit": audit,
    });
    if !failures.is_empty() {
        v["cleanup_failures"] = json!(failures);
    }
    if already_archived {
        v["already_archived"] = json!(true);
    }
    v
}

/// `mf archive <branch> -m <why>`: archive a live branch by hand under refs/mf/archived/, remove
/// it from the queue and every wait attached to its name, and record the reason in the audit log.
/// The caller holds neither FILE nor Forge.write; this takes both in the queue's order.
pub fn archive_manual(forge: &Forge, p: &Principal, repo_name: &str, branch: &str, why: &str) -> Result<serde_json::Value, Error> {
    archive_manual_at(forge, p, repo_name, branch, why, None)
}

/// As `archive_manual`, but only if the branch is still at `expected` (what `--in-main --yes`
/// checked) when the archive takes the queue lock. None means any live head.
pub fn archive_manual_at(forge: &Forge, p: &Principal, repo_name: &str, branch: &str, why: &str, expected: Option<&str>) -> Result<serde_json::Value, Error> {
    let why = clean_reason(why).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
    let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
    if full == MAIN {
        return Err(Error::BadRequest("main is never archived".into()));
    }
    if full.strip_prefix("refs/heads/").is_some_and(|n| n.starts_with("__dolt_")) {
        return Err(Error::BadRequest(format!("{branch} is a __dolt_ branch; mf never archives it")));
    }
    let repo = forge.repo(repo_name)?;
    // Runs before the archive takes the queue lock (a test hook for a request racing the archive).
    before_archive();
    let _q = crate::merge_queue::archive_lock().map_err(|e| Error::Refused(json!({ "error": format!("{e:#}") })))?;
    let _w = forge.write.lock().unwrap();
    let sha = match git::resolve(&repo, &full)? {
        Some(s) => s,
        None => {
            if let Some(a) = archived_info(&repo, &full)? {
                let pending_rows = pending_cleanup_rows(forge, repo_name, &full).map_err(Error::Internal)?;
                if let Some(pend) = pending_rows.first() {
                    if !may_archive_branch(forge, p, repo_name, &full)? {
                        return Err(Error::Forbidden(format!("you may not archive {branch}: it needs a maintainer, admin or owner who may push it, or its owner within its push scope")));
                    }
                    let pend = pend.clone();
                    let pending_ref = archived_ref(&pend.git_ref, &pend.sha).ok_or_else(|| Error::Internal(anyhow::anyhow!("invalid pending archive ref")))?;
                    drop(_w);
                    let audit = match ensure_archive_audit(&repo, &pend) {
                        Ok(Some(line)) => line["seq"].clone(),
                        Ok(None) => serde_json::Value::Null,
                        Err(e) => {
                            let failure = format!("recording the archive audit: {e:#}");
                            eprintln!("mf: {repo_name}: archiving {full}: {failure}");
                            if let Err(rec) = record_cleanup_failure(forge, repo_name, &full, std::slice::from_ref(&failure)) {
                                eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
                            }
                            return Ok(archive_manual_result(repo_name, &full, &pend.sha, &pending_ref, &pend.why, 0, vec![failure], serde_json::Value::Null, true));
                        }
                    };
                    let live = git::resolve(&repo, &full).map_err(Error::Internal)?;
                    let cleanup_live = live.as_deref().filter(|h| *h != pend.sha.as_str());
                    let (cancelled, failures) = cleanup_archived(forge, repo_name, &repo, &pend, cleanup_live);
                    if failures.is_empty() {
                        clear_cleanup_pending(forge, repo_name, &full).map_err(Error::Internal)?;
                    } else if let Err(rec) = record_cleanup_failure(forge, repo_name, &full, &failures) {
                        eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
                    }
                    return Ok(archive_manual_result(repo_name, &full, &pend.sha, &pending_ref, &pend.why, cancelled, failures, audit, true));
                }
                let short = &a.current.sha[..12.min(a.current.sha.len())];
                let manual: Vec<&ArchivedVersion> = a.versions.iter().filter(|v| v.manual).collect();
                if manual.is_empty() {
                    return Err(Error::BadRequest(format!(
                        "{branch} is already archived at {short} ({}) by a landing merge; restore it with plain git: git push origin {}:{full}",
                        a.current.archive_ref, a.current.archive_ref
                    )));
                }
                let versions: Vec<String> = manual.iter().map(|v| format!("{}@{}", branch, &v.sha[..12.min(v.sha.len())])).collect();
                let advice = if versions.len() == 1 {
                    format!("restore it with `mf archive --restore {}`", versions[0])
                } else {
                    format!("choose a version to restore with `mf archive --restore <branch>@<sha12>`: {}", versions.join(", "))
                };
                return Err(Error::BadRequest(format!("{branch} is already archived at {short} ({}); {advice}", a.current.archive_ref)));
            }
            return Err(Error::NotFound(format!("no branch {branch:?}")));
        }
    };
    if !may_archive_branch(forge, p, repo_name, &full)? {
        return Err(Error::Forbidden(format!("you may not archive {branch}: it needs a maintainer, admin or owner who may push it, or its owner within its push scope")));
    }
    if let Some(expected) = expected
        && sha != expected
    {
        return Err(Error::Refused(json!({ "error": format!("{branch} is now at {} (checked at {}); it moved before it could be archived, so it was not archived", &sha[..12.min(sha.len())], &expected[..12.min(expected.len())]) })));
    }
    if expected.is_some()
        && let Some(reason) = in_main_now_blocked(forge, repo_name, &repo, &full).map_err(Error::Internal)?
    {
        return Err(Error::Refused(json!({ "error": format!("{branch} {reason}; it was not archived") })));
    }
    // Remember the cleanup before the move: a kill after the branch moved still leaves a row.
    let pending = mark_cleanup_pending(forge, repo_name, &full, &sha, &why, &p.actor()).map_err(Error::Internal)?;
    stop_archive("before-move")?;
    let moved = archive_branch_detailed(&BareRefs::new(&repo), &full, &sha);
    // Simulate a delete that succeeded but whose subsequent read failed: keep the real moved
    // refs, then exercise the same handling as the actual uncertain outcome.
    #[cfg(test)]
    let moved = if stop_archive("unreadable-after-move").is_err() {
        assert!(matches!(moved, Ok(super::MoveOutcome::Moved(_))));
        Ok(super::MoveOutcome::BranchUnreadable(anyhow::anyhow!("injected: reading the branch failed after deletion")))
    } else {
        moved
    };
    let archived = match moved {
        Ok(super::MoveOutcome::Moved(a)) => a,
        Ok(super::MoveOutcome::NotMoved) => {
            if let Err(e) = clear_cleanup_pending(forge, repo_name, &full) {
                eprintln!("mf: {repo_name}: clearing pending cleanup for {full}: {e:#}");
            }
            let now = git::resolve(&repo, &full)?.map(|s| s[..12.min(s.len())].to_string()).unwrap_or_else(|| "nowhere".into());
            return Err(Error::Refused(json!({ "error": format!("{branch} moved to {now} and was not archived; try again") })));
        }
        Ok(super::MoveOutcome::DeleteFailed(e)) => {
            if let Err(e) = clear_cleanup_pending(forge, repo_name, &full) {
                eprintln!("mf: {repo_name}: clearing pending cleanup for {full}: {e:#}");
            }
            return Err(e.into());
        }
        Ok(super::MoveOutcome::BranchUnreadable(e)) => {
            return Err(unreadable_archive_failure(forge, repo_name, &full, &e));
        }
        Err(e) => {
            if let Err(e) = clear_cleanup_pending(forge, repo_name, &full) {
                eprintln!("mf: {repo_name}: clearing pending cleanup for {full}: {e:#}");
            }
            return Err(e.into());
        }
    };
    stop_archive("before-audit")?;
    // The audit line always comes right after the move, before any cleanup step can fail.
    let mut details = json!({ "ref": full, "sha": sha, "archived": archived, "why": why, "operation_id": pending.operation_id });
    caller_fields(&mut details);
    let audit = match crate::audit::append(&repo, p, "branch_archived", details) {
        Ok(line) => line["seq"].clone(),
        Err(e) => {
            let failure = format!("recording the archive audit: {e:#}");
            eprintln!("mf: {repo_name}: archiving {full}: {failure}");
            if let Err(rec) = record_cleanup_failure(forge, repo_name, &full, std::slice::from_ref(&failure)) {
                eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
            }
            return Ok(archive_manual_result(repo_name, &full, &sha, &archived, &why, 0, vec![failure], serde_json::Value::Null, false));
        }
    };
    stop_archive("before-cleanup")?;
    // Release the write lock before cancelling: its wake may write the stopped run's CI note.
    drop(_w);
    before_cleanup();
    let live = match git::resolve(&repo, &full) {
        Ok(v) => v,
        Err(e) => {
            let failure = format!("checking whether {branch} exists after the archive: {e:#}");
            eprintln!("mf: {repo_name}: archiving {full}: {failure}");
            if let Err(rec) = record_cleanup_failure(forge, repo_name, &full, std::slice::from_ref(&failure)) {
                eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {rec:#}");
            }
            return Ok(archive_manual_result(repo_name, &full, &sha, &archived, &why, 0, vec![failure], audit, false));
        }
    };
    // A branch pushed in the gap is new: only what belonged to the archived commit is cleaned.
    let cleanup_live = live.as_deref().filter(|h| *h != sha.as_str());
    let (cancelled, failures) = cleanup_archived(forge, repo_name, &repo, &pending, cleanup_live);
    if failures.is_empty() {
        if let Err(e) = clear_cleanup_pending(forge, repo_name, &full) {
            eprintln!("mf: {repo_name}: clearing pending cleanup for {full}: {e:#}");
        }
    } else if let Err(e) = record_cleanup_failure(forge, repo_name, &full, &failures) {
        eprintln!("mf: {repo_name}: recording pending cleanup failure for {full}: {e:#}");
    }
    crate::base::mark_queue_dirty(&forge.root.dir, repo_name);
    Ok(archive_manual_result(repo_name, &full, &sha, &archived, &why, cancelled, failures, audit, false))
}

/// `mf archive --restore <branch>[@<sha12>]`: restore the exact archived commit to its branch and
/// remove its archive ref. The branch is not queued and starts no CI run. Needs the push right.
pub fn restore_manual(forge: &Forge, p: &Principal, repo_name: &str, spec: &str) -> Result<serde_json::Value, Error> {
    let (branch, want) = split_spec(spec.trim());
    let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
    if full == MAIN {
        return Err(Error::BadRequest("main is never restored from an archive".into()));
    }
    let _q = crate::merge_queue::archive_lock().map_err(|e| Error::Refused(json!({ "error": format!("{e:#}") })))?;
    let repo = forge.repo(repo_name)?;
    if !may_push_branch(p, &full) {
        return Err(Error::Forbidden(format!("restoring {branch} needs the same right as pushing it")));
    }
    // Finish an interrupted cleanup while the branch is still absent, before restoring it.
    if let Err(e) = finish_pending_cleanup_for_locked(forge, repo_name, &full) {
        return Err(Error::Refused(json!({ "error": format!("{branch} has an unfinished archive cleanup: {e:#}") })));
    }
    let _w = forge.write.lock().unwrap();
    let Some(info) = archived_info(&repo, &full)? else {
        return Err(Error::NotFound(format!("no archived branch {branch:?}")));
    };
    let version = select_restore(&info.versions, want).map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("no archived branch") { Error::NotFound(msg) } else { Error::BadRequest(msg) }
    })?;
    let restored = restore_archived(&BareRefs::new(&repo), &full, version).map_err(|e| Error::Refused(json!({ "error": format!("{e:#}") })))?;
    let mut details = json!({ "ref": full, "sha": restored.sha, "archived": restored.archive_ref });
    caller_fields(&mut details);
    let audit = forge.audit(&repo, p, "branch_restored", details);
    crate::base::mark_queue_dirty(&forge.root.dir, repo_name);
    Ok(json!({
        "repo": repo_name, "ref": full, "sha": restored.sha, "restored": true,
        "archived": restored.archive_ref, "branch_existed": restored.branch_existed,
        "note": "restored exactly; it is not in the merge queue and starts no CI run by itself",
        "audit": audit,
    }))
}

/// One commit on main for the `--in-main` check: its id, committer time, and whole message.
struct MainLine {
    sha: String,
    ct: i64,
    message: String,
}

fn main_lines(repo: &Path, main: &str) -> Result<Vec<MainLine>> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["log", "--first-parent", "--reverse", "--format=%H%x1f%ct%x1f%B%x1e", main, "--"])
        .stderr(std::process::Stdio::piped())
        .output()
        .context("reading main's commits")?;
    if !out.status.success() {
        anyhow::bail!("reading main's commits failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut v = vec![];
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let mut f = rec.splitn(3, '\x1f');
        let (Some(sha), Some(ct), Some(message)) = (f.next(), f.next(), f.next()) else { continue };
        let Ok(ct) = ct.trim().parse::<i64>() else { continue };
        v.push(MainLine { sha: sha.trim().to_string(), ct, message: message.to_string() });
    }
    Ok(v)
}

/// The patch-id of every non-merge commit on main, computed in one log stream and one patch-id
/// process for the whole list (not once per branch): patch-id -> commits, oldest first.
fn main_patch_ids(repo: &Path, main: &str) -> Result<BTreeMap<String, Vec<String>>> {
    use std::process::{Command, Stdio};
    let mut log = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["log", "--first-parent", "--no-merges", "-p", "--binary", "--no-renames", "--no-color", "--no-ext-diff", "--format=commit %H", main])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running git log for main's patch-ids")?;
    let mut pid = Command::new("git")
        .args(["patch-id", "--verbatim"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running git patch-id for main")?;
    // Drain patch-id's output while writing its input: a full stdout pipe would stop it reading
    // stdin and deadlock a large log.
    let mut pid_stdout = pid.stdout.take().context("git patch-id's stdout")?;
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let mut v = Vec::new();
        pid_stdout.read_to_end(&mut v)?;
        Ok(v)
    });
    let mut out = log.stdout.take().context("git log's stdout")?;
    let mut inp = pid.stdin.take().context("git patch-id's stdin")?;
    let copied = std::io::copy(&mut out, &mut inp);
    drop(inp);
    copied.context("piping main's log to git patch-id")?;
    let log_status = log.wait().context("waiting for git log")?;
    let pid_status = pid.wait().context("waiting for git patch-id")?;
    let pid_bytes = reader.join().map_err(|_| anyhow::anyhow!("reading git patch-id output failed"))?.context("reading git patch-id output")?;
    if !log_status.success() || !pid_status.success() {
        anyhow::bail!("computing main's patch-ids failed");
    }
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in String::from_utf8_lossy(&pid_bytes).lines() {
        let mut f = line.split_whitespace();
        let (Some(pid), Some(sha)) = (f.next(), f.next()) else { continue };
        map.entry(pid.to_string()).or_default().push(sha.to_string());
    }
    Ok(map)
}

type PatchIdMap = std::sync::Arc<BTreeMap<String, Vec<String>>>;

/// Main's patch-ids are cached by repository and main commit: a second scan at the same main
/// commit reuses them, and a new main commit computes them once more.
fn main_patch_ids_cached(repo: &Path, main: &str) -> Result<PatchIdMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, String), PatchIdMap>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let key = (repo.to_path_buf(), main.to_string());
    if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned() {
        return Ok(v);
    }
    let map = std::sync::Arc::new(main_patch_ids(repo, main)?);
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() >= 32 {
        g.clear();
    }
    g.insert(key, std::sync::Arc::clone(&map));
    Ok(map)
}

/// A branch the `--in-main` check could not examine (for example unrelated histories), or could
/// not tell whether it is already in main (a matched main change was undone since).
pub struct UncheckedBranch {
    pub full: String,
    pub sha: String,
    pub why: String,
}

/// The result of one `--in-main` scan: candidates and branches that could not be checked.
pub struct InMainScan {
    pub rows: Vec<InMainRow>,
    pub unchecked: Vec<UncheckedBranch>,
}

enum BranchScan {
    Excluded,
    Row(InMainRow),
    Unchecked(UncheckedBranch),
}

/// One `--in-main` scan at a time across the server; a second caller is refused rather than
/// stacking scans on the same git repository.
static IN_MAIN_SCAN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn with_scan_lock<T>(f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    let _g = IN_MAIN_SCAN.try_lock().map_err(|_| Error::Refused(json!({ "error": "an --in-main scan is already running; try again" })))?;
    f()
}

/// Whether merging `head` into `onto` gives exactly `expected_tree`. Runs merge-tree against a
/// scratch object directory so nothing is written to the repo.
fn merge_tree_gives_tree(repo: &Path, onto: &str, head: &str, expected_tree: &str, scratch: &Path) -> Result<bool> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .env("GIT_OBJECT_DIRECTORY", scratch)
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", repo.join("objects"))
        .args(["merge-tree", "--write-tree", "--no-messages", onto, head])
        .stderr(std::process::Stdio::piped())
        .output()
        .context("running git merge-tree")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).lines().next().map(str::trim) == Some(expected_tree)),
        Some(1) => Ok(false),
        _ => anyhow::bail!("git merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// The time a branch was last pushed, when mf knows it (its recorded pusher), else the head
/// commit's committer date. Returns (RFC 3339 string, unix seconds, whether mf knew it).
fn last_pushed(c: &rusqlite::Connection, repo_name: &str, repo: &Path, full_ref: &str, head: &str) -> Result<(String, i64, bool)> {
    let from_mf = crate::store::branch_pushed_at(c, repo_name, full_ref)?;
    if let Some(at) = from_mf
        && let Ok(t) = chrono::DateTime::parse_from_rfc3339(&at)
    {
        return Ok((at, t.timestamp(), true));
    }
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["log", "-1", "--format=%ct%x1f%cI", head, "--"])
        .stderr(std::process::Stdio::null())
        .output()
        .context("reading a commit's date")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut f = text.trim().splitn(2, '\x1f');
    let ct = f.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let iso = f.next().unwrap_or("").to_string();
    Ok((iso, ct, false))
}

fn commit_tree(repo: &Path, sha: &str) -> Result<String> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["rev-parse", &format!("{sha}^{{tree}}")]).stderr(std::process::Stdio::null()).output().context("reading a commit's tree")?;
    if !out.status.success() {
        anyhow::bail!("git rev-parse {sha}^{{tree}} failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether `head` has no change of its own against its merge base with `main`.
fn branch_has_no_own_diff(repo: &Path, base: &str, head: &str) -> Result<bool> {
    Ok(commit_tree(repo, base)? == commit_tree(repo, head)?)
}

/// Whether a matched main commit is followed on main by a revert naming it; returns the latest
/// such revert's commit time.
fn reverted_at(lines: &[MainLine], matched: &str) -> Option<i64> {
    let mut seen = false;
    let mut last = None;
    for l in lines {
        if l.sha == matched {
            seen = true;
            continue;
        }
        if !seen {
            continue;
        }
        for target in crate::outcome::revert_targets(&l.message) {
            if matched.starts_with(&target) {
                last = Some(l.ct);
            }
        }
    }
    last
}

/// A branch whose content is already in main, with how it was found. `pushed_known` says whether
/// mf recorded the push time or this is the commit's committer date.
pub struct InMainRow {
    pub full: String,
    pub sha: String,
    pub last_pushed: String,
    pub pushed_known: bool,
    pub found_by: &'static str,
    pub main_commit: String,
    pub main_subject: String,
    pub issue: Option<String>,
}

/// The first parent of a commit, if it has one.
fn commit_parent(repo: &Path, sha: &str) -> Result<Option<String>> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["rev-list", "--parents", "-n", "1", sha])
        .stderr(std::process::Stdio::piped())
        .output()
        .context("reading a commit's parent")?;
    if !out.status.success() {
        anyhow::bail!("reading {sha}'s parent failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.split_whitespace().nth(1).map(str::to_string))
}

/// The blob at `path` in `commit`, or None when absent (including the empty parent of a root
/// commit). A missing path is None; an unreadable commit is an error.
fn path_blob(repo: &Path, commit: Option<&str>, path: &str) -> Result<Option<String>> {
    let Some(commit) = commit else { return Ok(None) };
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["ls-tree", "-z", commit, "--"])
        .arg(path)
        .stderr(std::process::Stdio::piped())
        .output()
        .context("reading a path's blob")?;
    if !out.status.success() {
        anyhow::bail!("reading {path} in {} failed: {}", &commit[..12.min(commit.len())], String::from_utf8_lossy(&out.stderr).trim());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(rec) = text.split('\0').find(|r| !r.is_empty()) else { return Ok(None) };
    let head = rec.split('\t').next().unwrap_or(rec);
    Ok(head.split_whitespace().nth(2).map(str::to_string))
}

/// The paths a non-merge commit changed against its first parent (all paths for a root commit).
fn paths_changed_by(repo: &Path, sha: &str) -> Result<Vec<String>> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "-z", "--no-renames", sha, "--"])
        .stderr(std::process::Stdio::piped())
        .output()
        .context("reading a commit's changed paths")?;
    if !out.status.success() {
        anyhow::bail!("reading {}'s changed paths failed: {}", &sha[..12.min(sha.len())], String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
}

/// The first path changed by `matched` whose blob on main today is the one from before `matched`
/// (including absent both before and today): that change was undone on main since.
fn undone_since(repo: &Path, main: &str, matched: &str) -> Result<Option<String>> {
    let parent = commit_parent(repo, matched)?;
    for path in paths_changed_by(repo, matched)? {
        let before = path_blob(repo, parent.as_deref(), &path)?;
        let today = path_blob(repo, Some(main), &path)?;
        if before == today {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Everything a `--in-main` check reads once for a repo at one main commit.
struct ScanContext {
    repo: PathBuf,
    repo_name: String,
    main: String,
    main_tree: String,
    lines: Vec<MainLine>,
    line_ix: BTreeMap<String, usize>,
    patch_ids: PatchIdMap,
    queued: HashSet<String>,
    conf: crate::repoconf::RepoConfig,
    open_reviews: BTreeSet<String>,
    open_threads: BTreeSet<String>,
    scratch: tempfile::TempDir,
    c: rusqlite::Connection,
    now: i64,
}

impl ScanContext {
    fn new(forge: &Forge, repo_name: &str, repo: &Path) -> Result<Option<ScanContext>> {
        let Some(main) = git::resolve(repo, MAIN)? else { return Ok(None) };
        let tree_out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["rev-parse", &format!("{main}^{{tree}}")])
            .stderr(std::process::Stdio::piped())
            .output()
            .context("reading main's tree")?;
        if !tree_out.status.success() {
            anyhow::bail!("reading main's tree failed: {}", String::from_utf8_lossy(&tree_out.stderr).trim());
        }
        let main_tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
        let lines = main_lines(repo, &main)?;
        let line_ix: BTreeMap<String, usize> = lines.iter().enumerate().map(|(i, l)| (l.sha.clone(), i)).collect();
        let patch_ids = main_patch_ids_cached(repo, &main)?;
        let queued = crate::merge_queue::queued_refs_checked(&forge.root, repo_name)?;
        let c = crate::store::open(&forge.root.dir)?;
        let conf = crate::repoconf::RepoConfig::load_or_default(repo);
        let mut open_reviews = BTreeSet::new();
        let mut open_threads = BTreeSet::new();
        if let Some(reviews) = crate::review::if_migrated(repo)? {
            for (_, _, d) in reviews {
                let Some(b) = d.branch else { continue };
                if d.closed.is_none() {
                    if d.threads_open > 0 {
                        open_threads.insert(b.clone());
                    }
                    open_reviews.insert(b);
                }
            }
        }
        let scratch = tempfile::tempdir().context("a scratch object directory for merge-tree")?;
        Ok(Some(ScanContext {
            repo: repo.to_path_buf(),
            repo_name: repo_name.to_string(),
            main,
            main_tree,
            lines,
            line_ix,
            patch_ids,
            queued,
            conf,
            open_reviews,
            open_threads,
            scratch,
            c,
            now: chrono::Utc::now().timestamp(),
        }))
    }

    /// Whether `m` is in `base..main`, where `base` is the branch's merge base with main.
    fn main_after_base(&self, base: &str, m: &str) -> Result<bool> {
        if let Some(bi) = self.line_ix.get(base) {
            return Ok(self.line_ix.get(m).is_some_and(|mi| mi > bi));
        }
        Ok(!git::is_ancestor(&self.repo, m, base)?)
    }

    fn scan_branch(&self, full: &str, sha: &str) -> Result<BranchScan> {
        let branch = full.trim_start_matches("refs/heads/");
        if self.conf.ignores(branch) || branch.starts_with("__dolt_") {
            return Ok(BranchScan::Excluded);
        }
        if self.queued.contains(full) || self.open_reviews.contains(full) || self.open_threads.contains(full) {
            return Ok(BranchScan::Excluded);
        }
        let (pushed_at, pushed_ts, pushed_known) = last_pushed(&self.c, &self.repo_name, &self.repo, full, sha)?;
        let recent = self.now.saturating_sub(pushed_ts) < 14 * 86400;
        // Check the merge base first: unrelated histories are cheaper to name plainly than to
        // compute a whole-diff patch-id against the empty tree, and a broken object is this
        // branch's unchecked line, never the end of the list.
        let base = match git::merge_bases(&self.repo, &self.main, sha)? {
            v if v.is_empty() => {
                return Ok(BranchScan::Unchecked(UncheckedBranch {
                    full: full.to_string(),
                    sha: sha.to_string(),
                    why: "could not be checked: unrelated histories (no merge base with main)".into(),
                }));
            }
            v => v[0].clone(),
        };
        // A recent branch with no diff of its own is excluded before the expensive checks; for
        // other branches merge-tree is tried first and the branch patch-id only if that fails.
        if recent && branch_has_no_own_diff(&self.repo, &base, sha)? {
            return Ok(BranchScan::Excluded);
        }
        let mut patch = if recent { git::branch_patch_id(&self.repo, Some(&self.main), sha)? } else { None };
        let subject = |s: &str| self.lines.iter().find(|l| l.sha == s).map(|l| l.message.lines().next().unwrap_or("").to_string()).unwrap_or_default();
        let by_tree = merge_tree_gives_tree(&self.repo, &self.main, sha, &self.main_tree, self.scratch.path())?;
        if !by_tree && patch.is_none() {
            patch = git::branch_patch_id(&self.repo, Some(&self.main), sha)?;
        }
        let mut found: Option<(&'static str, String)> = None;
        if by_tree {
            found = Some(("merge-tree", self.main.clone()));
        } else if let Some(pid) = &patch {
            // A whole-diff patch-id only counts when the matched main commit m is after the merge
            // base (the branch did not begin from a state that already had m) and merging the
            // branch into m changes nothing. If m's change has been undone on main since (any path
            // m changed has today the blob it had before m, besides a named revert), we cannot tell
            // whether the branch is new work or old work unintentionally repeated: say so.
            let mut pick = None;
            let mut undone_reason = None;
            for m in self.patch_ids.get(pid).into_iter().flatten() {
                if !self.main_after_base(&base, m)? {
                    continue;
                }
                let m_tree = commit_tree(&self.repo, m)?;
                if !merge_tree_gives_tree(&self.repo, m, sha, &m_tree, self.scratch.path())? {
                    continue;
                }
                if let Some(path) = undone_since(&self.repo, &self.main, m)? {
                    if undone_reason.is_none() {
                        let short = &m[..12.min(m.len())];
                        undone_reason = Some(if reverted_at(&self.lines, m).is_some() {
                            format!("main reverted {short} and {path} is undone since")
                        } else {
                            format!("main has undone {path} since {short}")
                        });
                    }
                    continue;
                }
                if reverted_at(&self.lines, m).is_some_and(|r| r > pushed_ts) {
                    if undone_reason.is_none() {
                        let short = &m[..12.min(m.len())];
                        undone_reason = Some(format!("main reverted {short} after the branch's last push"));
                    }
                    continue;
                }
                pick = Some(m.clone());
                break;
            }
            if let Some(m) = pick {
                found = Some(("patch-id", m));
            } else if let Some(reason) = undone_reason {
                return Ok(BranchScan::Unchecked(UncheckedBranch {
                    full: full.to_string(),
                    sha: sha.to_string(),
                    why: format!("could not be told: {reason}"),
                }));
            }
        }
        let Some((found_by, main_commit)) = found else { return Ok(BranchScan::Excluded) };
        Ok(BranchScan::Row(InMainRow {
            full: full.to_string(),
            sha: sha.to_string(),
            last_pushed: pushed_at,
            pushed_known,
            found_by,
            main_subject: subject(&main_commit),
            main_commit,
            issue: crate::base::issue_of(full),
        }))
    }
}

/// Find live branches in `repo_name` whose content is already in main, applying the exclusions:
/// an empty own diff pushed within 14 days, a queued branch, one with an open review or open
/// threads, a branch the repository ignores (and `__dolt_*`), and a patch-id match whose matched
/// main commit is before the merge base, not a no-change merge into that commit, or undone since
/// on main. Main's patch-ids are computed once for the whole scan and cached by main commit. A
/// branch with unrelated history or one that cannot be told is reported as unchecked rather than
/// failing the list.
fn find_in_main(forge: &Forge, repo_name: &str) -> Result<InMainScan> {
    let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(ctx) = ScanContext::new(forge, repo_name, &repo)? else { return Ok(InMainScan { rows: vec![], unchecked: vec![] }) };
    let mut rows = vec![];
    let mut unchecked = vec![];
    for (full, sha) in git::branches(&ctx.repo)? {
        if full == MAIN {
            continue;
        }
        match ctx.scan_branch(&full, &sha) {
            Ok(BranchScan::Row(r)) => rows.push(r),
            Ok(BranchScan::Unchecked(u)) => unchecked.push(u),
            Ok(BranchScan::Excluded) => {}
            Err(e) => unchecked.push(UncheckedBranch { full, sha, why: format!("could not be checked: {e:#}") }),
        }
    }
    Ok(InMainScan { rows, unchecked })
}

/// `mf archive --in-main`: list branches whose content is already in main.
pub fn list_in_main(forge: &Forge, repo_name: &str) -> Result<serde_json::Value, Error> {
    with_scan_lock(|| {
        let scan = find_in_main(forge, repo_name)?;
        let branches: Vec<serde_json::Value> = scan
            .rows
            .iter()
            .map(|r| {
                let mut v = json!({
                    "repo": repo_name, "ref": r.full, "branch": r.full.trim_start_matches("refs/heads/"),
                    "sha": r.sha, "last_pushed": r.last_pushed, "pushed_time_known": r.pushed_known,
                    "found_by": r.found_by, "main_commit": r.main_commit, "main_subject": r.main_subject,
                    "issue": r.issue,
                });
                if r.found_by == "patch-id" {
                    v["note"] = json!(format!("landed as {}; main has changed since", &r.main_commit[..12.min(r.main_commit.len())]));
                }
                v
            })
            .collect();
        let unchecked: Vec<serde_json::Value> = scan
            .unchecked
            .iter()
            .map(|u| {
                json!({
                    "repo": repo_name, "ref": u.full, "branch": u.full.trim_start_matches("refs/heads/"),
                    "sha": u.sha, "why": u.why,
                })
            })
            .collect();
        Ok(json!({ "repo": repo_name, "branches": branches, "unchecked": unchecked }))
    })
}

/// `mf archive --in-main --yes`: archive exactly the listed branches (at the heads the list
/// named), rechecking each listed branch at its head and not the whole repository again. Only a
/// maintainer, admin or owner may do this; a repo whose caller lacks that is an error the caller
/// skips, leaving others to go on.
pub fn apply_in_main(forge: &Forge, p: &Principal, repo_name: &str, listed: &[(String, String)]) -> Result<serde_json::Value, Error> {
    if p.read_only || p.role == Role::Reader || p.runner_profile().is_some() || p.no_merge {
        return Err(Error::Forbidden(format!("--yes on {repo_name} needs a maintainer, admin or owner")));
    }
    with_scan_lock(|| {
        let mut archived = vec![];
        let mut skipped = vec![];
        if listed.is_empty() {
            return Ok(json!({ "repo": repo_name, "archived": archived, "skipped": skipped }));
        }
        let repo = forge.repo(repo_name).map_err(|e| anyhow::anyhow!("{e}"))?;
        let ctx = ScanContext::new(forge, repo_name, &repo)?;
        for (ref_name, sha) in listed {
            let full = git::branch_ref(ref_name).map_err(|e| Error::BadRequest(e.to_string()))?;
            let Some(ctx) = &ctx else {
                skipped.push(json!({ "ref": full, "sha": sha, "why": "no longer listed (head moved or no longer in main)" }));
                continue;
            };
            let live = match git::resolve(&ctx.repo, &full) {
                Ok(v) => v,
                Err(e) => {
                    skipped.push(json!({ "ref": full, "sha": sha, "why": format!("could not be checked: {e:#}") }));
                    continue;
                }
            };
            let Some(head) = live else {
                skipped.push(json!({ "ref": full, "sha": sha, "why": "no longer listed (head moved or no longer in main)" }));
                continue;
            };
            if &head != sha {
                skipped.push(json!({ "ref": full, "existing": sha, "sha": head, "why": "head moved since the list" }));
                continue;
            }
            match ctx.scan_branch(&full, &head) {
                Ok(BranchScan::Row(row)) if row.sha == *sha => {
                    // Pass the checked sha into the archive: a push between this check and the
                    // archive must not archive the new head under "already in main".
                    match archive_manual_at(forge, p, repo_name, &full, "already in main", Some(row.sha.as_str())) {
                        Ok(v) => archived.push(v),
                        Err(e) => skipped.push(json!({ "ref": full, "sha": sha, "why": e.to_string() })),
                    }
                }
                Ok(BranchScan::Row(row)) => {
                    skipped.push(json!({ "ref": full, "existing": sha, "sha": row.sha, "why": "head moved since the list" }));
                }
                Ok(BranchScan::Unchecked(u)) => skipped.push(json!({ "ref": full, "sha": sha, "why": u.why })),
                Ok(BranchScan::Excluded) => skipped.push(json!({ "ref": full, "sha": sha, "why": "no longer listed (head moved or no longer in main)" })),
                Err(e) => skipped.push(json!({ "ref": full, "sha": sha, "why": format!("could not be checked: {e:#}") })),
            }
        }
        Ok(json!({ "repo": repo_name, "archived": archived, "skipped": skipped }))
    })
}

/// `mf archive --replaced`: list live branches whose issue landed under another branch name. Only a
/// list: never archives automatically.
pub fn list_replaced(forge: &Forge, repo_name: &str) -> Result<serde_json::Value, Error> {
    let repo = forge.repo(repo_name)?;
    let log = crate::audit_map::read_saying(&repo, "archive")?;
    let mut landed: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for line in log.text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["event"] != "merge" {
            continue;
        }
        let (Some(r), Some(sha)) = (v["ref"].as_str(), v["sha"].as_str()) else { continue };
        let Some(issue) = crate::base::issue_of(r) else { continue };
        landed.entry(issue).or_default().push(json!({
            "ref": r, "branch": r.trim_start_matches("refs/heads/"), "sha": sha,
            "at": v["at"], "previous_main": v["previous_main"], "by": v["actor"],
        }));
    }
    let mut out = vec![];
    let c = crate::store::open(&forge.root.dir)?;
    let conf = crate::repoconf::RepoConfig::load_or_default(&repo);
    for (full, sha) in git::branches(&repo)? {
        if full == MAIN {
            continue;
        }
        let branch = full.trim_start_matches("refs/heads/");
        if conf.ignores(branch) || branch.starts_with("__dolt_") {
            continue;
        }
        let Some(issue) = crate::base::issue_of(&full) else { continue };
        let Some(other): Option<Vec<_>> = landed.get(&issue).map(|v| v.iter().filter(|m| m["ref"].as_str() != Some(full.as_str())).cloned().collect()) else { continue };
        if other.is_empty() {
            continue;
        }
        let (pushed_at, _, pushed_known) = last_pushed(&c, repo_name, &repo, &full, &sha)?;
        out.push(json!({
            "repo": repo_name, "ref": full, "branch": full.trim_start_matches("refs/heads/"),
            "sha": sha, "issue": issue, "last_pushed": pushed_at, "pushed_time_known": pushed_known,
            "landed_elsewhere": other,
        }));
    }
    Ok(json!({ "repo": repo_name, "branches": out }))
}


#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    tests::serial()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refs::testing::MemoryRefs;

    /// Archive tests share the queue lock; serialize the ones that take it.
    static TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(super) fn serial() -> std::sync::MutexGuard<'static, ()> {
        TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_manual_archive_moves_a_branch_compare_and_swap_and_refuses_main() {
        let sha = "1111111111111111111111111111111111111111";
        let moved = "2222222222222222222222222222222222222222";
        let refs = MemoryRefs::new();
        refs.put("refs/heads/agent/x", sha);
        let archived = archive_branch(&refs, "refs/heads/agent/x", sha).unwrap().unwrap();
        assert_eq!(archived, "refs/mf/archived/agent/x/111111111111");
        assert_eq!(refs.get("refs/heads/agent/x"), None);
        assert_eq!(refs.get(&archived).as_deref(), Some(sha));
        // A branch pushed since the head the caller resolved is left alone; nothing archived.
        let refs = MemoryRefs::new();
        refs.put("refs/heads/agent/y", moved);
        assert_eq!(archive_branch(&refs, "refs/heads/agent/y", sha).unwrap(), None);
        assert_eq!(refs.get("refs/heads/agent/y").as_deref(), Some(moved));
        assert_eq!(refs.get("refs/mf/archived/agent/y/111111111111"), None);
        // main is never archived.
        let refs = MemoryRefs::new();
        refs.put("refs/heads/main", sha);
        assert_eq!(archive_branch(&refs, "refs/heads/main", sha).unwrap(), None);
        assert_eq!(refs.get("refs/heads/main").as_deref(), Some(sha));
    }

    #[test]
    fn restore_is_an_exact_undo_and_completes_an_interrupted_restore() {
        let sha = "1111111111111111111111111111111111111111";
        let other = "2222222222222222222222222222222222222222";
        let v = ArchivedVersion { sha: sha.into(), archive_ref: "refs/mf/archived/agent/x/111111111111".into(), manual: true, by: None, role: None, on_behalf_of: None, at: None, why: None, seq: 1 };
        // Restore creates the branch, then removes the archive ref.
        let refs = MemoryRefs::new();
        refs.put(&v.archive_ref, sha);
        let r = restore_archived(&refs, "refs/heads/agent/x", &v).unwrap();
        assert_eq!((r.sha.as_str(), r.branch_existed), (sha, false));
        assert_eq!(refs.get("refs/heads/agent/x").as_deref(), Some(sha));
        assert_eq!(refs.get(&v.archive_ref), None);
        // Both exist at the same commit (crash between steps): next restore finishes it.
        let refs = MemoryRefs::new();
        refs.put(&v.archive_ref, sha);
        refs.put("refs/heads/agent/x", sha);
        let r = restore_archived(&refs, "refs/heads/agent/x", &v).unwrap();
        assert!(r.branch_existed);
        assert_eq!(refs.get("refs/heads/agent/x").as_deref(), Some(sha));
        assert_eq!(refs.get(&v.archive_ref), None);
        // A branch of that name exists at another commit: refused, both untouched.
        let refs = MemoryRefs::new();
        refs.put(&v.archive_ref, sha);
        refs.put("refs/heads/agent/x", other);
        let e = restore_archived(&refs, "refs/heads/agent/x", &v).unwrap_err().to_string();
        assert!(e.contains("exists at 222222222222") && e.contains("refusing"), "{e}");
        assert_eq!(refs.get("refs/heads/agent/x").as_deref(), Some(other));
        assert_eq!(refs.get(&v.archive_ref).as_deref(), Some(sha));
    }

    #[test]
    fn selecting_an_archived_version_refuses_ambiguity_and_filters_landed_merges() {
        let v = |sha: &str, manual: bool| ArchivedVersion { sha: sha.into(), archive_ref: format!("refs/mf/{}/agent/x/{}", if manual { "archived" } else { "merged" }, &sha[..12]), manual, by: None, role: None, on_behalf_of: None, at: None, why: None, seq: 1 };
        let a = "1111111111111111111111111111111111111111";
        let b = "2222222222222222222222222222222222222222";
        let versions = vec![v(a, false), v(a, true), v(b, true)];
        assert!(select_restore(&versions, None).unwrap_err().to_string().contains("2 archived versions"));
        assert_eq!(select_restore(&versions, Some(&a[..12])).unwrap().sha, a);
        assert_eq!(select_restore(&versions, Some(&b[..12])).unwrap().sha, b);
        assert_eq!(split_spec("agent/x@111111111111"), ("agent/x", Some("111111111111")));
        assert_eq!(split_spec("agent/x"), ("agent/x", None));
        assert_eq!(split_spec("agent/x@nothex"), ("agent/x@nothex", None));
        assert!(select_restore(&[v(a, false)], None).is_err(), "landed merges are not restored as manual archives");
    }

    fn p128(user: &str, role: Role, agent: Option<&str>, no_merge: bool, read_only: bool, push: Option<Vec<&str>>) -> Principal {
        Principal { user: user.into(), role, agent: agent.map(str::to_string), repos: None, read_repos: None, expires: None, read_only, push: push.map(|v| v.into_iter().map(str::to_string).collect()), no_merge }
    }

    fn last_audit(repo: &Path, event: &str) -> serde_json::Value {
        let (log, _) = crate::audit::read(repo).unwrap();
        log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).rfind(|v| v["event"] == event).unwrap_or_else(|| panic!("no {event} audit line in {log}"))
    }

    #[test]
    fn manual_archive_records_who_when_why_reports_it_and_restore_is_an_exact_undo() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/x", Some("main"), "a");
        let full = "refs/heads/agent/x";
        crate::store::open(&f.forge.root.dir).unwrap().execute("INSERT INTO branch_owner (repo, git_ref, actor) VALUES ('r', ?1, 'alex')", [full]).unwrap();
        let _caller = crate::caller::serving(Some(crate::caller::Caller { principal: "spiffe://t/t/default/z/z/a/dev-archive".into(), session: Some("s1".into()), run: None }));
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/x", "  old work\n").unwrap();
        drop(_caller);
        assert_eq!((r["ref"].as_str(), r["sha"].as_str(), r["why"].as_str()), (Some(full), Some(sha.as_str()), Some("old work")));
        let archive_ref = format!("refs/mf/archived/agent/x/{}", &sha[..12]);
        assert_eq!(r["archived"], archive_ref);
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        assert_eq!(git::resolve(&f.bare, &archive_ref).unwrap().as_deref(), Some(sha.as_str()));
        let a = last_audit(&f.bare, "branch_archived");
        assert_eq!((a["ref"].as_str(), a["sha"].as_str(), a["archived"].as_str(), a["why"].as_str(), a["actor"].as_str(), a["role"].as_str()), (Some(full), Some(sha.as_str()), Some(archive_ref.as_str()), Some("old work"), Some("alex"), Some("owner")));
        assert!(a["at"].as_str().is_some_and(|t| !t.is_empty()), "{a}");
        assert_eq!((a["caller"].as_str(), a["caller_session"].as_str()), (Some("spiffe://t/t/default/z/z/a/dev-archive"), Some("s1")), "{a}");
        // Read-only status, outcome and review show all find it and say how it comes back.
        let st = f.forge.status("r", "agent/x").unwrap();
        assert_eq!(st["archived"]["why"], "old work", "{st}");
        let why = st["reasons"][0].as_str().unwrap();
        assert!(why.contains("archived by alex: old work") && why.contains("archive --restore agent/x@"), "{why}");
        let o = f.forge.outcome("r", Some("agent/x"), None).unwrap();
        assert_eq!(o["branches"][0]["archived"]["why"], "old work", "{o}");
        assert_eq!(o["branches"][0]["archives"][0]["sha"], sha.as_str(), "{o}");
        let rs = f.forge.review_show("r", "agent/x").unwrap();
        assert_eq!(rs["archived"]["by"], "alex", "{rs}");
        assert_eq!(rs["archived"]["restore"], format!("mf -R r archive --restore agent/x@{}", &sha[..12]));

        // Reasons are plain text, required and length-limited.
        for bad in ["", "  \n\t ", &format!("{}\nnext", "a".repeat(10)), &"x".repeat(501)] {
            let e = archive_manual(&f.forge, &f.owner, "r", "agent/other", bad).unwrap_err();
            assert!(matches!(e, Error::BadRequest(_)), "{bad:?}: {e:?}");
        }
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/other").unwrap(), None);

        // Restore puts the exact commit back, removes the archive ref, and is not queued and starts no CI.
        let rest = restore_manual(&f.forge, &f.owner, "r", "agent/x").unwrap();
        assert_eq!(rest["sha"], sha.as_str(), "{rest}");
        assert!(rest["note"].as_str().unwrap().contains("not in the merge queue and starts no CI run"), "{rest}");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()));
        assert_eq!(git::resolve(&f.bare, &archive_ref).unwrap(), None);
        let b = last_audit(&f.bare, "branch_restored");
        assert_eq!((b["ref"].as_str(), b["sha"].as_str(), b["archived"].as_str()), (Some(full), Some(sha.as_str()), Some(archive_ref.as_str())));
        assert!(crate::merge_queue::queued_refs(&f.forge.root, "r").is_empty(), "restore queues nothing");
        let st = f.forge.status("r", "agent/x").unwrap();
        assert!(st["archived"].is_null(), "{st}");
        assert!(!st["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").contains("archived")), "{st}");
        assert!(restore_manual(&f.forge, &f.owner, "r", "agent/x").is_err(), "nothing left to restore");

        // Archive then create another branch of that name: restore refuses and keeps both.
        let a1 = archive_manual(&f.forge, &f.owner, "r", "agent/x", "first").unwrap();
        let newsha = f.commit_file("agent/x", Some("main"), "new", "new\n");
        let e = restore_manual(&f.forge, &f.owner, "r", "agent/x").unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e:?}");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(newsha.as_str()));
        assert_eq!(git::resolve(&f.bare, a1["archived"].as_str().unwrap()).unwrap().as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn manual_archive_ends_queue_when_green_ci_ask_review_and_a_new_branch_starts_clean() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let a = f.commit("agent/a", Some("main"), "a");
        let b = f.commit("agent/b", Some("main"), "b");
        let other = f.commit("agent/other", Some("main"), "other");
        let _wg = f.commit("agent/wg", Some("main"), "wg");
        let full_a = "refs/heads/agent/a";
        // The queue has a and b; wg has a when-green request.
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into(), "agent/b".into()], true).unwrap();
        // Both are mid-batch: open entries with candidate refs under test.
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            for (full, sha) in [(full_a, &a), ("refs/heads/agent/b", &b)] {
                let id: i64 = c.query_row("SELECT id FROM merge_queue WHERE repo = 'r' AND git_ref = ?1", [full], |r| r.get(0)).unwrap();
                c.execute("UPDATE merge_queue SET state = 'rebased', sha = ?2 WHERE id = ?1", rusqlite::params![id, sha]).unwrap();
                git::set_ref(&f.bare, &format!("refs/mf/queue/{id}"), sha, "test candidate").unwrap();
            }
        }
        crate::merge_queue::add_when_green(&f.forge, &f.owner, "r", &["agent/wg".into()]).unwrap();
        assert!(crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full_a));
        assert_eq!(crate::merge_queue::when_green_requests(&f.forge).unwrap().iter().filter(|w| w.git_ref == "refs/heads/agent/wg").count(), 1);
        // A waiting spool run for a and one for other.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = |git_ref: &str, sha: &str| crate::hooks::Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::store::spool_add(&c, &job(full_a, &a)).unwrap();
        crate::store::spool_add(&c, &job("refs/heads/agent/other", &other)).unwrap();
        assert_eq!(crate::store::spool_waiting(&c).unwrap().len(), 2);
        // Live runs: a's (cancelled), and other and main at the same commit as a? other at its own;
        // make two live runs at a's commit on another branch and on main to prove only a is stopped.
        let stops: Vec<_> = (0..3).map(|_| (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<String>)))).collect();
        let guards: Vec<_> = [
            ("r", a.as_str(), full_a),
            ("r", a.as_str(), "refs/heads/agent/twin"),
            ("r", a.as_str(), "refs/heads/main"),
        ]
        .into_iter()
        .zip(stops.iter())
        .map(|((repo, sha, r), (stop, cancelled))| crate::ci_drain::LiveRun::add(&f.forge.root.dir, repo, sha, r, false, stop, cancelled, Arc::new(|| {})))
        .collect();
        // Open passkey asks for a and b.
        let digest = "d".repeat(64);
        let ask = |full: &str, sha: &str, id: &str| {
            let action = crate::policy::merge_action("r", full, sha, &["f".into()], &digest);
            let m = crate::merge_asks::Merge { git_ref: full.into(), sha: sha.into(), repo: "r".into(), digest: digest.clone() };
            crate::merge_asks::ask(&c, "alex", "alex", &action, &m, id, b"n").unwrap();
        };
        ask(full_a, &a, "ask-a");
        ask("refs/heads/agent/b", &b, "ask-b");
        // a has a request and an open review thread.
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        f.forge.review_thread(&f.owner, "r", "agent/a", crate::review::Act::Open { anchor: None, body: "please fix".into() }).unwrap();
        let before = f.forge.review_show("r", "agent/a").unwrap();
        assert_eq!((before["requested"].as_bool(), before["threads"].as_array().unwrap().len()), (Some(true), 1), "{before}");
        crate::store::set_branch_owner(&c, "r", full_a, "alex").unwrap();
        crate::store::set_branch_caller(&c, "r", full_a, "pusher", "alex", None, false).unwrap();

        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "done with it").unwrap();
        assert_eq!(r["ci_cancelled"].as_u64(), Some(1), "{r}");
        // a left the queue, b stayed, and a's entry is closed as archived; branch_owner stays.
        let q = crate::merge_queue::load(&f.forge).unwrap();
        let ea = q.iter().find(|e| e.git_ref == full_a).unwrap();
        assert_eq!(ea.state, "archived");
        assert!(ea.why.contains("done with it"), "{}", ea.why);
        let eb = q.iter().find(|e| e.git_ref == "refs/heads/agent/b").unwrap();
        assert!(eb.open() && eb.state == "rebased", "the other branch in the batch stays as it was: {:?}", eb.state);
        assert!(git::resolve(&f.bare, &format!("refs/mf/queue/{}", eb.id)).unwrap().is_some(), "its candidate ref stays");
        assert!(git::resolve(&f.bare, &format!("refs/mf/queue/{}", ea.id)).unwrap().is_none(), "archived branch's candidate ref is gone");
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full_a));
        // An old reader of the queue copes with the new closed state: load and outcome carry it,
        // queue lists do not show it, and the row is in the finished rows retention keeps.
        let board = f.forge.queue(Some("r")).unwrap();
        assert!(board.as_array().unwrap().iter().all(|i| i["ref"] != full_a), "archived branch not on the queue board: {board}");
        let out_a = f.forge.outcome("r", Some("agent/a"), None).unwrap();
        assert!(out_a["branches"][0]["queue"].as_array().unwrap().iter().any(|q| q["state"] == "archived"), "{out_a}");
        assert_eq!(crate::store::branch_owner(&c, "r", full_a).unwrap().as_deref(), Some("alex"));
        assert!(crate::store::branch_caller(&c, "r", full_a, "pusher").unwrap().is_none(), "per-branch callers cleared");
        // Waiting CI for a is gone; other's is still waiting.
        let waiting = crate::store::spool_waiting(&c).unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0].git_ref, "refs/heads/agent/other");
        // Only a's live run was cancelled, not the same commit on another branch or main.
        assert!(stops[0].0.load(Ordering::SeqCst) && stops[0].1.lock().unwrap().as_deref().is_some_and(|s| s.contains("archived")));
        assert!(!stops[1].0.load(Ordering::SeqCst) && stops[1].1.lock().unwrap().is_none(), "another branch at the same commit is untouched");
        assert!(!stops[2].0.load(Ordering::SeqCst) && stops[2].1.lock().unwrap().is_none(), "main at the same commit is untouched");
        // Passkey asks: a's ends withdrawn, b's stays live.
        let aa = crate::merge_asks::load(&c, "ask-a").unwrap().unwrap();
        assert_eq!((aa.ended.as_deref(), aa.live()), (Some("withdrawn"), false));
        assert!(crate::merge_asks::load(&c, "ask-b").unwrap().unwrap().live(), "b's ask stays");
        // The review closed as archived; request and open threads no longer count, verdict is kept.
        let (_, _, doc) = crate::review::of_branch(&f.bare, full_a).unwrap().unwrap();
        assert_eq!(doc.closed.as_deref(), Some("archived"));
        assert!(doc.verdicts.iter().any(|v| v.verdict == "request"), "verdict notes are not deleted");
        let after = f.forge.review_show("r", "agent/a").unwrap();
        assert_eq!((after["requested"].as_bool(), after["threads"].as_array().unwrap().len()), (Some(false), 0), "{after}");
        let st_after = f.forge.status("r", "agent/a").unwrap();
        assert_eq!(st_after["requested"].as_bool(), Some(false), "archived branch's request no longer counts: {st_after}");
        assert_eq!(after["archived"]["why"], "done with it", "{after}");
        let open = f.forge.review_threads("r", "agent/a", true).unwrap();
        assert!(open["threads"].as_array().unwrap().is_empty(), "{open}");
        // when-green mark ends when its branch is archived.
        archive_manual(&f.forge, &f.owner, "r", "agent/wg", "not needed").unwrap();
        assert!(crate::merge_queue::when_green_requests(&f.forge).unwrap().iter().all(|w| w.git_ref != "refs/heads/agent/wg"));
        // A new branch of the old name starts clean: no archive, no old open request/threads, no queue.
        let newsha = f.commit_file("agent/a", Some("main"), "fresh", "fresh\n");
        let st = f.forge.status("r", "agent/a").unwrap();
        assert_eq!(st["sha"], newsha.as_str());
        assert!(st["archived"].is_null(), "{st}");
        assert!(!st["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").contains("archived")), "{st}");
        let rs = f.forge.review_show("r", "agent/a").unwrap();
        assert!(rs["archived"].is_null(), "{rs}");
        assert_eq!((rs["requested"].as_bool(), rs["threads"].as_array().unwrap().len(), rs["review"].is_null()), (Some(false), 0, true), "{rs}");
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full_a));
        drop(guards);
    }

    #[test]
    fn archive_and_restore_enforce_queue_lock_cas_and_push_rights() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/x", Some("main"), "a");
        let full = "refs/heads/agent/x";
        // Queue busy: refuse instead of waiting for a long batch.
        let held = crate::merge_queue::hold_file();
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/x", "why").unwrap_err();
        assert!(matches!(e, Error::Refused(ref v) if v["error"] == "the queue is busy, try again"), "{e:?}");
        drop(held);
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()));

        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let dev_scoped = p128("alex", Role::Agent, Some("dev"), true, false, Some(vec!["agent/dev*"]));
        let other_dev = p128("alex", Role::Agent, Some("someone-else"), true, false, None);
        let read_only = Principal { read_only: true, ..f.owner.clone() };
        let runner = p128("alex", Role::Agent, Some("runner.rust"), false, false, None);
        let maintainer = p128("maint", Role::Agent, None, false, false, None);
        let owner_dev = Principal { no_merge: true, ..f.owner.clone() };
        crate::store::set_branch_owner(&c, "r", full, "dev").unwrap();
        let odsha = f.commit("agent/owner-dev", Some("main"), "od");
        crate::store::set_branch_owner(&c, "r", "refs/heads/agent/owner-dev", "someone-else").unwrap();
        let e = archive_manual(&f.forge, &owner_dev, "r", "agent/owner-dev", "why").unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "an owner's developer token is still a developer for archiving another branch: {e:?}");
        let _ = odsha;
        for (p, what) in [(&read_only, "read-only"), (&runner, "runner"), (&other_dev, "another developer"), (&dev_scoped, "outside the push scope")] {
            let e = archive_manual(&f.forge, p, "r", "agent/x", "why").unwrap_err();
            assert!(matches!(e, Error::Forbidden(_)), "{what}: {e:?}");
        }
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()));
        // A developer may archive its own branch within its push scope.
        let scoped_own = "agent/dev-own";
        let _dsha = f.commit(scoped_own, Some("main"), "d");
        crate::store::set_branch_owner(&c, "r", "refs/heads/agent/dev-own", "dev").unwrap();
        assert!(archive_manual(&f.forge, &dev_scoped, "r", scoped_own, "mine").is_ok());
        // Restore needs the same right as pushing it (a developer without an ownership check,
        // but still within its push scope and not a reader or runner).
        let outside = p128("alex", Role::Agent, Some("outsider"), false, false, Some(vec!["agent/other*"]));
        for (p, what) in [(&read_only, "read-only"), (&runner, "runner"), (&outside, "outside scope")] {
            let e = restore_manual(&f.forge, p, "r", scoped_own).unwrap_err();
            assert!(matches!(e, Error::Forbidden(_)), "{what}: {e:?}");
        }
        assert!(restore_manual(&f.forge, &dev_scoped, "r", scoped_own).is_ok());
        // A maintainer can archive another owner's branch, and main is never archived.
        assert!(archive_manual(&f.forge, &maintainer, "r", "agent/x", "from maintainer").is_ok());
        let e = archive_manual(&f.forge, &f.owner, "r", "main", "no").unwrap_err();
        assert!(matches!(e, Error::BadRequest(_)), "{e:?}");
        // Already archived and missing are refused plainly.
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/x", "again").unwrap_err();
        assert!(matches!(e, Error::BadRequest(ref m) if m.contains("already archived")), "{e:?}");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/nope", "why").unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
        // Ambiguous restore refuses naming versions; @sha12 chooses one.
        let older = f.commit_file(scoped_own, Some("main"), "d2", "older\n");
        archive_manual(&f.forge, &f.owner, "r", scoped_own, "older").unwrap();
        let own2 = f.commit_file(scoped_own, Some("main"), "d2", "newer\n");
        assert_ne!(older, own2);
        archive_manual(&f.forge, &f.owner, "r", scoped_own, "newer").unwrap();
        let e = restore_manual(&f.forge, &f.owner, "r", scoped_own).unwrap_err();
        assert!(matches!(e, Error::BadRequest(ref m) if m.contains("archived versions") && m.contains("@")), "{e:?}");
        let spec = format!("{scoped_own}@{}", &own2[..12]);
        assert!(restore_manual(&f.forge, &f.owner, "r", &spec).is_ok());
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/dev-own").unwrap().as_deref(), Some(own2.as_str()));
    }

    fn bare_ref(f: &crate::testfx::Fx, r: &str, sha: &str) {
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", r, sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    fn bare_commit(f: &crate::testfx::Fx, tree: &str, parent: Option<&str>, msg: &str, ts: Option<i64>) -> String {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("--git-dir").arg(&f.bare).args(["commit-tree", tree]);
        if let Some(p) = parent {
            cmd.args(["-p", p]);
        }
        cmd.args(["-m", msg]);
        cmd.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t");
        if let Some(ts) = ts {
            let d = format!("{ts} +0000");
            cmd.env("GIT_AUTHOR_DATE", &d).env("GIT_COMMITTER_DATE", &d);
        }
        let o = cmd.output().unwrap();
        assert!(o.status.success(), "commit-tree: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn commit_at(f: &crate::testfx::Fx, branch: &str, from: &str, file: &str, body: &str, ts: i64) -> String {
        f.git(&["checkout", "-q", "-B", branch, from]);
        let path = f.d.path().join("w").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        f.git(&["add", "-A"]);
        let d = format!("{ts} +0000");
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(f.d.path().join("w"))
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", file])
            .env("GIT_AUTHOR_DATE", &d)
            .env("GIT_COMMITTER_DATE", &d)
            .output()
            .unwrap();
        assert!(o.status.success(), "commit at date: {}", String::from_utf8_lossy(&o.stderr));
        f.publish(branch)
    }

    fn main_at(f: &crate::testfx::Fx, file: &str, body: &str, msg: &str, ts: i64) {
        f.git(&["checkout", "-q", "main"]);
        let path = f.d.path().join("w").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        f.git(&["add", "-A"]);
        let d = format!("{ts} +0000");
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(f.d.path().join("w"))
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", msg])
            .env("GIT_AUTHOR_DATE", &d)
            .env("GIT_COMMITTER_DATE", &d)
            .output()
            .unwrap();
        assert!(o.status.success(), "main commit: {}", String::from_utf8_lossy(&o.stderr));
        f.publish("main");
    }

    #[test]
    fn in_main_lists_both_ways_with_exclusions_and_yes_rechecks_every_head() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        // The base for branches whose content main later acquires.
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let now = chrono::Utc::now().timestamp();
        // 1. merge-tree: branch and main make the same change, with different commit objects.
        let base0 = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _dup = commit_at(&f, "agent/dup", &base0, "dup.txt", "same\n", now - 250);
        main_at(&f, "dup.txt", "same\n", "dup main", now - 200);
        let _main_dup = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        // 2. patch-id only: branch's whole diff equals an earlier main commit but main moved on
        //    the same line since, so merging it does not give main's tree.
        main_at(&f, "p.txt", "a\n", "a", now - 1000);
        let p1 = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        main_at(&f, "p.txt", "b\n", "b", now - 900);
        let p2 = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        main_at(&f, "p.txt", "c\n", "c", now - 800);
        let pid_branch = commit_at(&f, "agent/pid", &p1, "p.txt", "b\n", now - 700);
        // 3. Recent empty branch (same tree as main): excluded; old empty branch: included.
        let tree_o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-parse", "refs/heads/main^{tree}"]).output().unwrap();
        assert!(tree_o.status.success());
        let tree = String::from_utf8_lossy(&tree_o.stdout).trim().to_string();
        let main_now = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let recent = bare_commit(&f, &tree, Some(&main_now), "same tree recent", Some(now - 10));
        bare_ref(&f, "refs/heads/agent/recent-empty", &recent);
        let old = bare_commit(&f, &tree, Some(&main_now), "same tree old", Some(now - 20 * 86400));
        bare_ref(&f, "refs/heads/agent/old-empty", &old);
        // 4. Queued branch, open review, open thread: excluded while they are open.
        let _queued = commit_at(&f, "agent/queued", &base0, "q.txt", "q\n", now - 350);
        main_at(&f, "q.txt", "q\n", "q main", now - 300);
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/queued".into()], true).unwrap();
        let _reviewed = commit_at(&f, "agent/reviewed", &base0, "rev.txt", "rev\n", now - 450);
        main_at(&f, "rev.txt", "rev\n", "rev main", now - 400);
        f.forge.request_review(&f.owner, "r", "agent/reviewed", Some("look".into()), None).unwrap();
        let _threaded = commit_at(&f, "agent/threaded", &base0, "thr.txt", "thr\n", now - 550);
        main_at(&f, "thr.txt", "thr\n", "thr main", now - 500);
        f.forge.request_review(&f.owner, "r", "agent/threaded", None, None).unwrap();
        f.forge.review_thread(&f.owner, "r", "agent/threaded", crate::review::Act::Open { anchor: None, body: "fix".into() }).unwrap();
        // 5. Reverted: patch-id matched a main commit reverted after the branch's last push.
        let rev_base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let reverted_branch = commit_at(&f, "agent/reverted", &rev_base, "rv.txt", "yes\n", now - 5 * 86400);
        // Pin the main commit before the revert. At the revived branch's timestamp the
        // same parent, tree, message and identity would make it the very same commit.
        main_at(&f, "rv.txt", "yes\n", "rv.txt", now - 100);
        let main_rv = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        // Revert on main by removing rv.txt, with a message naming main_rv.
        f.git(&["checkout", "-q", "main"]);
        std::fs::remove_file(f.d.path().join("w/rv.txt")).unwrap();
        f.git(&["add", "-A"]);
        let msg = format!("Revert \"rv\"\n\nThis reverts commit {main_rv}.");
        let o = std::process::Command::new("git").arg("-C").arg(f.d.path().join("w")).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", &msg]).env("GIT_AUTHOR_DATE", format!("{now} +0000")).env("GIT_COMMITTER_DATE", format!("{now} +0000")).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        f.publish("main");
        // A distinct branch repeating the undone change after the revert is still unchecked.
        let revived = commit_at(&f, "agent/revived", &rev_base, "rv.txt", "yes\n", now + 5);
        let _ = (base, pid_branch, reverted_branch, revived);

        let list = list_in_main(&f.forge, "r").unwrap();
        let rows = list["branches"].as_array().unwrap();
        let by = |name: &str| rows.iter().find(|r| r["branch"] == name).cloned();
        let duprow = by("agent/dup").unwrap_or_else(|| panic!("dup missing: {list}"));
        assert_eq!(duprow["found_by"], "merge-tree", "{duprow}");
        assert_eq!(duprow["main_commit"].as_str(), Some(git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap().as_str()), "{duprow}");
        assert_eq!(duprow["pushed_time_known"], false, "{duprow}");
        assert!(duprow["last_pushed"].as_str().is_some_and(|s| !s.is_empty()), "{duprow}");
        assert!(duprow["main_subject"].as_str().is_some_and(|s| !s.is_empty()), "{duprow}");
        let pid = by("agent/pid").unwrap_or_else(|| panic!("pid missing: {list}"));
        assert_eq!((pid["found_by"].as_str(), pid["main_commit"].as_str()), (Some("patch-id"), Some(p2.as_str())), "{pid}");
        assert_eq!(pid["note"].as_str(), Some(format!("landed as {}; main has changed since", &p2[..12]).as_str()), "{pid}");
        assert_eq!(by("agent/old-empty").unwrap()["found_by"], "merge-tree");
        assert!(by("agent/recent-empty").is_none(), "recent empty excluded: {list}");
        assert!(by("agent/queued").is_none(), "queued excluded: {list}");
        assert!(by("agent/reviewed").is_none(), "open review excluded: {list}");
        assert!(by("agent/threaded").is_none(), "open thread excluded: {list}");
        let un = list["unchecked"].as_array().unwrap();
        let unrow = |name: &str| un.iter().find(|u| u["branch"] == name).cloned().unwrap_or_else(|| panic!("{name} unchecked missing: {list}"));
        assert!(by("agent/reverted").is_none(), "reverted after push not listed: {list}");
        assert!(unrow("agent/reverted")["why"].as_str().unwrap().contains("could not be told"), "{list}");
        assert!(by("agent/revived").is_none(), "pushed again after a revert whose change is undone is not listed: {list}");
        let rev = unrow("agent/revived");
        assert!(rev["why"].as_str().unwrap().contains("could not be told"), "{list}");
        let _ = main_rv;

        // --yes archives exactly the listed heads; a moved head is skipped, the rest archived.
        let listed: Vec<(String, String)> = rows.iter().map(|r| (r["ref"].as_str().unwrap().to_string(), r["sha"].as_str().unwrap().to_string())).collect();
        let moved_full = "refs/heads/agent/dup";
        let moved_new = f.commit_file("agent/dup", Some("agent/dup"), "moved.txt", "moved\n");
        let res = apply_in_main(&f.forge, &f.owner, "r", &listed).unwrap();
        assert!(res["skipped"].as_array().unwrap().iter().any(|s| s["ref"] == moved_full), "{res}");
        assert_eq!(git::resolve(&f.bare, moved_full).unwrap().as_deref(), Some(moved_new.as_str()), "moved branch stays");
        let archived_refs: Vec<&str> = res["archived"].as_array().unwrap().iter().filter_map(|a| a["ref"].as_str()).collect();
        assert!(archived_refs.contains(&"refs/heads/agent/pid") && archived_refs.contains(&"refs/heads/agent/old-empty") && !archived_refs.contains(&"refs/heads/agent/revived"), "{res}");
        let a = last_audit(&f.bare, "branch_archived");
        assert_eq!(a["why"], "already in main", "{a}");
        // A developer cannot apply --yes.
        let dev = p128("alex", Role::Agent, Some("dev"), true, false, None);
        let e = apply_in_main(&f.forge, &dev, "r", &[]).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
        let owner_dev = Principal { no_merge: true, ..f.owner.clone() };
        let e = apply_in_main(&f.forge, &owner_dev, "r", &[]).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "a developer token cannot run --yes even on an owner: {e:?}");
        // Listing is readable by a reader token (the route checks RepoRead).
        assert!(list_in_main(&f.forge, "r").is_ok());
    }

    fn commit_changes_at(f: &crate::testfx::Fx, branch: &str, from: Option<&str>, changes: &[(&str, Option<&str>)], msg: &str, ts: i64) -> String {
        f.git(&["checkout", "-q", "-B", branch, from.unwrap_or("main")]);
        for (file, body) in changes {
            let path = f.d.path().join("w").join(file);
            match body {
                Some(body) => {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, body).unwrap();
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        f.git(&["add", "-A"]);
        let d = format!("{ts} +0000");
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(f.d.path().join("w"))
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", msg])
            .env("GIT_AUTHOR_DATE", &d)
            .env("GIT_COMMITTER_DATE", &d)
            .output()
            .unwrap();
        assert!(o.status.success(), "commit at date: {}", String::from_utf8_lossy(&o.stderr));
        f.publish(branch);
        f.git(&["rev-parse", branch]).trim().to_string()
    }

    #[test]
    fn in_main_drops_undone_and_rewritten_matches_and_checks_merge_into_the_matched_commit() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        // Base with a file main will later undo and two identical blocks for the collision case.
        let base = commit_changes_at(
            &f,
            "main",
            None,
            &[("u.txt", Some("old\n")), ("blocks.txt", Some("p\nq\nr\na\nsame\nb\np\nq\nr\na\nsame\nb\np\nq\nr\n"))],
            "base",
            now - 6000,
        );

        // (a) X lands, is reverted on main, and a new branch reverts the revert.
        let _x = commit_changes_at(&f, "agent/x", Some(&base), &[("x.txt", Some("x\n"))], "x branch", now - 5000);
        let m_x = commit_changes_at(&f, "main", Some(&base), &[("x.txt", Some("x\n"))], "land x", now - 4900);
        let _rev = commit_changes_at(&f, "main", Some(&m_x), &[("x.txt", None)], &format!("Revert \"land x\"\n\nThis reverts commit {m_x}."), now - 4800);
        let tip = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _rr = commit_changes_at(&f, "agent/revert-revert", Some(&tip), &[("x.txt", Some("x\n"))], "bring x back", now - 4700);

        // (b) main sets flag on (m), later off, a branch forked after off sets it on again.
        let on = commit_changes_at(&f, "main", Some(&tip), &[("flag.txt", Some("on\n"))], "flag on", now - 4600);
        let _off = commit_changes_at(&f, "main", Some(&on), &[("flag.txt", Some("off\n"))], "flag off", now - 4500);
        let after_off = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _again = commit_changes_at(&f, "agent/flag-again", Some(&after_off), &[("flag.txt", Some("on\n"))], "flag on again", now - 4400);

        // (c) two identical blocks: branch changes the second, main changes the first.
        let _second = commit_changes_at(
            &f,
            "agent/second",
            Some(&after_off),
            &[("blocks.txt", Some("p\nq\nr\na\nsame\nb\np\nq\nr\na\nchanged\nb\np\nq\nr\n"))],
            "second block",
            now - 4300,
        );
        let _first = commit_changes_at(
            &f,
            "main",
            Some(&after_off),
            &[("blocks.txt", Some("p\nq\nr\na\nchanged\nb\np\nq\nr\na\nsame\nb\np\nq\nr\n"))],
            "first block",
            now - 4200,
        );

        // An ordinary undo after the fork, without a commit message that names a revert.
        let fork = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _u = commit_changes_at(&f, "agent/undone", Some(&fork), &[("u.txt", Some("new\n"))], "use new u", now - 4100);
        let m_u = commit_changes_at(&f, "main", Some(&fork), &[("u.txt", Some("new\n"))], "use new u on main", now - 4000);
        let _undo = commit_changes_at(&f, "main", Some(&m_u), &[("u.txt", Some("old\n"))], "restore old u", now - 3900);

        // A landed branch whose lines main changed later stays listed, with the new wording.
        let fork2 = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _v = commit_changes_at(&f, "agent/changed-later", Some(&fork2), &[("v.txt", Some("v\n"))], "v branch", now - 3800);
        let m_v = commit_changes_at(&f, "main", Some(&fork2), &[("v.txt", Some("v\n"))], "land v", now - 3700);
        let _later = commit_changes_at(&f, "main", Some(&m_v), &[("v.txt", Some("v2\n"))], "change v again", now - 3600);

        let list = list_in_main(&f.forge, "r").unwrap();
        let rows = list["branches"].as_array().unwrap();
        let un = list["unchecked"].as_array().unwrap();
        let by = |name: &str| rows.iter().find(|r| r["branch"] == name).cloned();
        let unby = |name: &str| un.iter().find(|u| u["branch"] == name).cloned();
        assert!(by("agent/x").is_none(), "(a) reverted X is not listed: {list}");
        let ux = unby("agent/x").unwrap_or_else(|| panic!("(a) X should be could-not-be-told: {list}"));
        assert!(ux["why"].as_str().unwrap().contains("could not be told") && ux["why"].as_str().unwrap().contains("x.txt"), "{ux}");
        assert!(by("agent/revert-revert").is_none(), "(a) reverting the revert is not listed as already in main: {list}");
        assert!(by("agent/flag-again").is_none(), "(b) setting flag on again after off is not listed as an old main commit: {list}");
        assert!(by("agent/second").is_none(), "(c) changing the second identical block is not merged into the first-block commit: {list}");
        assert!(by("agent/undone").is_none(), "ordinary undo is not listed: {list}");
        let uu = unby("agent/undone").unwrap_or_else(|| panic!("ordinary undo should be could-not-be-told: {list}"));
        assert!(uu["why"].as_str().unwrap().contains("could not be told") && uu["why"].as_str().unwrap().contains("u.txt"), "{uu}");
        let later = by("agent/changed-later").unwrap_or_else(|| panic!("landed then changed later is listed: {list}"));
        assert_eq!(later["found_by"], "patch-id", "{later}");
        assert_eq!(later["main_commit"], m_v.as_str(), "{later}");
        assert_eq!(later["note"].as_str(), Some(format!("landed as {}; main has changed since", &m_v[..12]).as_str()), "{later}");
    }

    #[test]
    fn replaced_lists_only_branches_whose_issue_landed_under_another_name() {
        let f = crate::testfx::fx();
        let _a = f.commit("agent/mf-123-first", Some("main"), "a");
        let b = f.commit("agent/mf-123-second", Some("main"), "b");
        let _c = f.commit("agent/mf-9-other", Some("main"), "c");
        f.note_on(&b, "refs/heads/agent/mf-123-second", "pass", 1, "2026-12-15T10:00:00Z");
        let _ = f.forge.merge(&f.owner, "r", "agent/mf-123-second").unwrap();
        let l = list_replaced(&f.forge, "r").unwrap();
        let rows = l["branches"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{l}");
        assert_eq!(rows[0]["branch"], "agent/mf-123-first", "{l}");
        assert_eq!(rows[0]["issue"], "mf-123", "{l}");
        assert_eq!(rows[0]["landed_elsewhere"][0]["branch"], "agent/mf-123-second", "{l}");
        assert!(rows.iter().all(|r| r["branch"] != "agent/mf-9-other"));
        // The branch whose name landed is not listed.
        assert!(rows.iter().all(|r| r["branch"] != "agent/mf-123-second"));
    }



    #[test]
    fn mirror_never_selects_archived_refs_even_under_refs_mf_star() {
        let all: Vec<String> = [
            "refs/heads/main",
            "refs/heads/agent/x",
            "refs/mf/audit",
            "refs/mf/merged/agent/x/111111111111",
            "refs/mf/archived/agent/x/222222222222",
            "refs/mf/archived/agent/y/333333333333",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let sel = crate::mirror::select_refs(&["refs/mf/*".into()], &all).unwrap();
        assert_eq!(sel, vec!["refs/mf/audit".to_string(), "refs/mf/merged/agent/x/111111111111".to_string()]);
        assert!(crate::mirror::select_refs(&["refs/mf/archived/agent/x/222222222222".into()], &all).is_err(), "an explicit archived pattern selects nothing");
        let sel = crate::mirror::select_refs(&["main".into(), "audit".into(), "refs/mf/archived/*".into()], &all).unwrap();
        assert_eq!(sel, vec!["refs/heads/main".to_string(), "refs/mf/audit".to_string()]);
    }

    #[test]
    fn an_archived_ref_survives_git_gc_and_older_readers_ignore_unknown_refs_and_events() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit_file("agent/x", Some("main"), "unique-archived-file", "archived body\n");
        archive_manual(&f.forge, &f.owner, "r", "agent/x", "keep it").unwrap();
        // A commit reachable only from the archived ref stays through an aggressive gc.
        let out = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["gc", "--quiet", "--prune=now"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["cat-file", "-e", &format!("{sha}:unique-archived-file")]).output().unwrap();
        assert!(o.status.success(), "archived commit/tree/blob reachable through refs/mf/archived stays after gc");
        let listing = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-list", "--objects", "--all"]).output().unwrap();
        assert!(String::from_utf8_lossy(&listing.stdout).contains("unique-archived-file"), "LFS's --all object scan sees the archived tree");
        // Unknown/new refs and audit events do not trip the old-style passes and readings.
        bare_ref(&f, "refs/mf/future/thing", &sha);
        crate::audit::append(&f.bare, &f.owner, "event_from_a_newer_mf", json!({"x": 1})).unwrap();
        assert!(crate::archive::archive_recorded(&f.forge.root).unwrap().is_empty());
        let o = f.forge.outcome("r", Some("agent/x"), None).unwrap();
        assert_eq!(o["branches"][0]["archived"]["why"], "keep it", "{o}");
        assert_eq!(git::branches(&f.bare).unwrap().iter().filter(|(r, _)| r == "refs/heads/agent/x").count(), 0);
        // Raw archive ref with no audit line (e.g. from a mirror/rollback) still reads with unknown who.
        bare_ref(&f, "refs/mf/archived/agent/raw/444444444444", &sha);
        let st = f.forge.status("r", "agent/x").unwrap();
        assert_eq!(st["archived"]["why"], "keep it", "{st}");
    }



    #[test]
    #[ignore]
    fn measure_in_main_on_300_branches_and_2000_main_commits() {
        use std::io::Write;
        let f = crate::testfx::fx();
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let mut child = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["fast-import", "--quiet"]).stdin(std::process::Stdio::piped()).spawn().unwrap();
        {
            let mut w = std::io::BufWriter::new(child.stdin.take().unwrap());
            for i in 0..2000 {
                if i == 0 {
                    write!(w, "commit refs/heads/main\ncommitter T <t@t> 1700000000 +0000\ndata 4\nmain\nfrom {base}\n").unwrap();
                } else {
                    write!(w, "commit refs/heads/main\ncommitter T <t@t> {t} +0000\ndata 4\nmain\n", t = 1700000000 + i).unwrap();
                }
                let body = format!("line {i}\n");
                write!(w, "M 100644 inline main.txt\ndata {}\n{body}\n", body.len()).unwrap();
            }
            // Main's last commit adds files that all 300 branches add separately (same blobs).
            write!(w, "commit refs/heads/main\ncommitter T <t@t> 1700009999 +0000\ndata 4\nmain\n").unwrap();
            for j in 0..300 {
                let body = format!("branch {j}\n");
                write!(w, "M 100644 inline b{j}.txt\ndata {}\n{body}\n", body.len()).unwrap();
            }
            for j in 0..300 {
                let body = format!("branch {j}\n");
                let t = 1700000000i64 - j;
                write!(w, "commit refs/heads/agent/b{j}\ncommitter T <t@t> {t} +0000\ndata 6\nbranch\nfrom {base}\nM 100644 inline b{j}.txt\ndata {}\n{body}\n", body.len()).unwrap();
            }
            w.flush().unwrap();
        }
        assert!(child.wait().unwrap().success());
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["gc", "--quiet"]).output().unwrap();
        assert!(o.status.success());
        let t0 = std::time::Instant::now();
        let list = list_in_main(&f.forge, "r").unwrap();
        let elapsed = t0.elapsed();
        let rows = list["branches"].as_array().unwrap();
        eprintln!("MEASURE 300 branches / 2000 main commits: {:.2}s, {} rows", elapsed.as_secs_f64(), rows.len());
        assert_eq!(rows.len(), 300);
    }


    #[test]
    #[ignore]
    fn measure_in_main_on_a_clone_of_microforge_itself() {
        let src = std::env::var("MF_BENCH_BARE").expect("set MF_BENCH_BARE to a bare clone of microforge with main");
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let link = root.repos_dir().join("microforge.git");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        let forge = Forge::new(root);
        let t0 = std::time::Instant::now();
        let first = list_in_main(&forge, "microforge").unwrap();
        let first_elapsed = t0.elapsed();
        let t1 = std::time::Instant::now();
        let second = list_in_main(&forge, "microforge").unwrap();
        let second_elapsed = t1.elapsed();
        let rows = first["branches"].as_array().map(Vec::len).unwrap_or(0);
        let unchecked = first["unchecked"].as_array().map(Vec::len).unwrap_or(0);
        eprintln!(
            "MEASURE microforge clone: first scan {:.2}s ({rows} rows, {unchecked} unchecked), cached second scan {:.2}s",
            first_elapsed.as_secs_f64(),
            second_elapsed.as_secs_f64()
        );
        assert_eq!(first["branches"].as_array().map(Vec::len), second["branches"].as_array().map(Vec::len));
    }

    #[test]
    fn restore_creates_the_branch_with_compare_and_swap_and_does_not_overwrite_a_raced_branch() {
        struct RaceOnRestore<'a> {
            inner: MemoryRefs,
            sha: &'a str,
            raced: std::cell::Cell<bool>,
        }
        impl Refs for RaceOnRestore<'_> {
            fn capabilities() -> crate::adapters::Capabilities {
                MemoryRefs::capabilities()
            }
            fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
                self.inner.resolve(full_ref)
            }
            fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
                if full_ref == "refs/heads/agent/x" && new == Some(self.sha) && !self.raced.replace(true) {
                    self.inner.put("refs/heads/agent/x", "3333333333333333333333333333333333333333");
                }
                self.inner.swap(full_ref, new, old, msg)
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
        }
        let sha = "1111111111111111111111111111111111111111";
        let archive = "refs/mf/archived/agent/x/111111111111";
        let refs = RaceOnRestore { inner: MemoryRefs::new(), sha, raced: std::cell::Cell::new(false) };
        refs.inner.put(archive, sha);
        let version = ArchivedVersion { sha: sha.into(), archive_ref: archive.into(), manual: true, by: None, role: None, on_behalf_of: None, at: None, why: None, seq: 1 };
        assert!(restore_archived(&refs, "refs/heads/agent/x", &version).is_err(), "a raced branch is not overwritten");
        assert_eq!(refs.inner.get("refs/heads/agent/x").as_deref(), Some("3333333333333333333333333333333333333333"), "existing branch kept");
        assert_eq!(refs.inner.get(archive).as_deref(), Some(sha), "archive ref still kept");
    }

    #[test]
    fn archive_compare_and_swap_keeps_a_branch_that_moves_while_the_archive_ref_is_made() {
        struct Racing<'a> {
            inner: MemoryRefs,
            moved: &'a str,
            raced: std::cell::Cell<bool>,
        }
        impl Refs for Racing<'_> {
            fn capabilities() -> crate::adapters::Capabilities {
                MemoryRefs::capabilities()
            }
            fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
                self.inner.resolve(full_ref)
            }
            fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
                let r = self.inner.swap(full_ref, new, old, msg);
                // The push lands right after the archive ref is created, before the branch delete.
                if r.is_ok() && full_ref.starts_with(ARCHIVED_PREFIX) && new.is_some() && !self.raced.replace(true) {
                    self.inner.put("refs/heads/agent/x", self.moved);
                }
                r
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
        }
        let sha = "1111111111111111111111111111111111111111";
        let moved = "2222222222222222222222222222222222222222";
        let refs = Racing { inner: MemoryRefs::new(), moved, raced: std::cell::Cell::new(false) };
        refs.inner.put("refs/heads/agent/x", sha);
        let got = archive_branch(&refs, "refs/heads/agent/x", sha).unwrap();
        assert_eq!(got, None, "the push won: nothing is archived");
        assert_eq!(refs.inner.get("refs/heads/agent/x").as_deref(), Some(moved), "the pushed branch is not deleted");
        assert_eq!(refs.inner.get("refs/mf/archived/agent/x/111111111111"), None, "the archive ref is rolled back");
    }
    #[test]
    fn in_main_names_unchecked_skips_ignored_and_dolt_and_refuses_dolt_archive() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        f.commit_file("main", Some("main"), ".mf/config.toml", "ignore_branches = [\"ignored/*\"]\n");
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _ok = commit_at(&f, "agent/ok", &base, "ok.txt", "ok\n", now - 250);
        main_at(&f, "ok.txt", "ok\n", "ok main", now - 200);
        let _ignored = commit_at(&f, "ignored/mf-55-x", &base, "ig.txt", "ig\n", now - 250);
        main_at(&f, "ig.txt", "ig\n", "ig main", now - 200);
        let _dolt = commit_at(&f, "__dolt_remote_info__", &base, "dolt.txt", "d\n", now - 250);
        // An unrelated history has no merge base; merge-tree refuses it, and the scan names it.
        f.git(&["checkout", "-q", "--orphan", "agent/orphan"]);
        std::fs::write(f.d.path().join("w/orphan.txt"), "orphan\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "orphan"]);
        f.publish("agent/orphan");
        let list = list_in_main(&f.forge, "r").unwrap();
        let rows = list["branches"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["branch"] == "agent/ok"), "the list continues past the unchecked branch: {list}");
        assert!(rows.iter().all(|r| r["branch"] != "ignored/mf-55-x"), "ignored branch not listed: {list}");
        assert!(rows.iter().all(|r| r["branch"] != "__dolt_remote_info__"), "__dolt_ branch not listed: {list}");
        assert!(rows.iter().all(|r| r["branch"] != "agent/orphan"), "unchecked branch not listed as in main: {list}");
        let un = list["unchecked"].as_array().unwrap();
        let orphan = un.iter().find(|u| u["branch"] == "agent/orphan").unwrap_or_else(|| panic!("orphan unchecked missing: {list}"));
        assert!(orphan["why"].as_str().unwrap().starts_with("could not be checked:"), "{orphan}");
        let e = archive_manual(&f.forge, &f.owner, "r", "__dolt_remote_info__", "why").unwrap_err();
        assert!(matches!(e, Error::BadRequest(ref m) if m.contains("__dolt_")), "{e:?}");
        // --replaced leaves ignored and __dolt_ branches out too.
        let landed = f.commit_file("agent/mf-55-landed", Some("main"), "landed55.txt", "x\n");
        f.note_on(&landed, "refs/heads/agent/mf-55-landed", "pass", 1, "2026-12-15T10:00:00Z");
        let _ = f.forge.merge(&f.owner, "r", "agent/mf-55-landed").unwrap();
        let rep = list_replaced(&f.forge, "r").unwrap();
        assert!(rep["branches"].as_array().unwrap().iter().all(|r| r["branch"] != "ignored/mf-55-x"), "{rep}");
    }

    #[test]
    fn archiving_lets_a_cancelled_ci_runs_wake_take_the_write_lock() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/live", Some("main"), "live");
        let full = "refs/heads/agent/live";
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(None));
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let got_write = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forge = std::sync::Arc::clone(&f.forge);
        let (w, g) = (std::sync::Arc::clone(&woke), std::sync::Arc::clone(&got_write));
        let _guard = crate::ci_drain::LiveRun::add(
            &f.forge.root.dir,
            "r",
            &sha,
            full,
            false,
            &stop,
            &cancelled,
            std::sync::Arc::new(move || {
                // A real run's wake moves it on and writes its CI note, which needs forge.write.
                g.store(forge.write.try_lock().is_ok(), std::sync::atomic::Ordering::SeqCst);
                w.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/live", "old work").unwrap();
        assert_eq!(r["ci_cancelled"].as_u64(), Some(1), "{r}");
        assert!(woke.load(std::sync::atomic::Ordering::SeqCst), "the cancelled run was woken");
        assert!(got_write.load(std::sync::atomic::Ordering::SeqCst), "wake could take forge.write: archive must not hold it across the cancel");
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst));
        assert!(cancelled.lock().unwrap().as_deref().is_some_and(|s| s.contains("archived")));
    }

    #[test]
    fn archive_audits_before_cleanup_runs_all_steps_and_retries_half_done_cleanup() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let _a = f.commit("agent/a", Some("main"), "a");
        let full = "refs/heads/agent/a";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("asks");
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "half done").unwrap();
        assert!(r["audit"].as_u64().is_some() || r["audit"].is_null(), "audit attempted: {r}");
        let a = last_audit(&f.bare, "branch_archived");
        assert_eq!(a["why"], "half done", "the audit line was written before cleanup: {a}");
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        assert!(r["cleanup_failures"].as_array().is_some_and(|v| v.iter().any(|x| x.as_str().unwrap_or("").contains("injected"))), "{r}");
        let refusal = pending_cleanup_blocking_push(&f.forge.root.dir, "r", full).unwrap_or_default();
        assert!(refusal.contains("injected") && refusal.contains("half done"), "push refusal quotes the failure, not just the reason: {refusal}");
        // Queue cleanup succeeded even though the later ask step failed.
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full));
        // Review cleanup still ran after the failing step.
        let (_, _, doc) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert_eq!(doc.closed.as_deref(), Some("archived"), "review closed despite ask step failure");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_some(), "cleanup marked pending");

        // A second mf archive finishes the pending cleanup instead of refusing already archived,
        // without writing a second audit line.
        let r2 = archive_manual(&f.forge, &f.owner, "r", "agent/a", "half done").unwrap();
        assert_eq!((r2["already_archived"].as_bool(), r2["cleanup_failures"].is_null()), (Some(true), true), "{r2}");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none());
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("branch_archived") && l.contains("refs/heads/agent/a")).count(), 1, "one audit line: {log}");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/a", "again").unwrap_err();
        assert!(matches!(e, Error::BadRequest(ref m) if m.contains("already archived")), "{e:?}");

        // The next queue pass also finishes a half-done cleanup.
        let _b = f.commit("agent/b", Some("main"), "b");
        let fullb = "refs/heads/agent/b";
        f.forge.request_review(&f.owner, "r", "agent/b", Some("look b".into()), None).unwrap();
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("review");
        let rb = archive_manual(&f.forge, &f.owner, "r", "agent/b", "later").unwrap();
        assert!(rb["cleanup_failures"].as_array().is_some(), "{rb}");
        let (_, _, open) = crate::review::of_branch(&f.bare, fullb).unwrap().unwrap();
        assert!(open.closed.is_none(), "review step failed first");
        assert!(pending_cleanup(&f.forge, "r", fullb).unwrap().is_some());
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", fullb).unwrap().is_none(), "queue pass cleared pending cleanup");
        let (_, _, closed) = crate::review::of_branch(&f.bare, fullb).unwrap().unwrap();
        assert_eq!(closed.closed.as_deref(), Some("archived"), "queue pass finished closing the review");
    }

    #[test]
    fn apply_in_main_refuses_a_branch_pushed_between_the_check_and_the_archive() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let old = commit_at(&f, "agent/race", &base, "race.txt", "race\n", now - 250);
        main_at(&f, "race.txt", "race\n", "race main", now - 200);
        let list = list_in_main(&f.forge, "r").unwrap();
        let row = list["branches"].as_array().unwrap().iter().find(|r| r["branch"] == "agent/race").cloned().unwrap_or_else(|| panic!("race missing: {list}"));
        assert_eq!(row["sha"].as_str(), Some(old.as_str()));
        let new = f.commit_file("agent/race-next", Some("agent/race"), "next.txt", "next\n");
        let bare = f.bare.clone();
        let pushed = new.clone();
        *BEFORE_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            let o = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&bare)
                .args(["update-ref", "refs/heads/agent/race", &pushed])
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }));
        let res = apply_in_main(&f.forge, &f.owner, "r", &[("refs/heads/agent/race".into(), old.clone())]).unwrap();
        assert!(res["archived"].as_array().unwrap().is_empty(), "{res}");
        let skipped = res["skipped"].as_array().unwrap();
        assert!(skipped.iter().any(|s| s["ref"] == "refs/heads/agent/race" && s["why"].as_str().unwrap_or("").contains("moved before it could be archived")), "the checked sha is passed into archive: {res}");
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/race").unwrap().as_deref(), Some(new.as_str()));
        assert!(archived_info(&f.bare, "refs/heads/agent/race").unwrap().is_none());
        assert!(pending_cleanup(&f.forge, "r", "refs/heads/agent/race").unwrap().is_none(), "no pending cleanup when the branch moved before the archive");
        assert!(BEFORE_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none());
    }

    #[test]
    fn apply_in_main_skips_a_branch_queued_or_reviewed_between_the_list_and_its_move() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        let base0 = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        for (branch, file) in [("agent/q", "q.txt"), ("agent/rev", "rev.txt"), ("agent/thr", "thr.txt")] {
            let _ = commit_at(&f, branch, &base0, file, &format!("{branch}\n"), now - 500);
            main_at(&f, file, &format!("{branch}\n"), &format!("main {branch}"), now - 400);
        }
        let list = list_in_main(&f.forge, "r").unwrap();
        let rows = list["branches"].as_array().unwrap();
        let listed = |branch: &str| {
            rows.iter().find(|r| r["branch"] == branch).cloned().unwrap_or_else(|| panic!("{branch} missing: {list}"))
        };
        let full_of = |branch: &str| format!("refs/heads/{branch}");
        // Each scenario: a request arrives after the list checked the branch, before the archive
        // takes its lock. The fresh check under the lock skips it with the request's reason.
        for (branch, expected) in [("agent/q", "queued"), ("agent/rev", "open review"), ("agent/thr", "open review threads")] {
            let row = listed(branch);
            let sha = row["sha"].as_str().unwrap().to_string();
            let full = full_of(branch);
            let root = f.forge.root.clone();
            let owner = f.owner.clone();
            let branch_owned = branch.to_string();
            *BEFORE_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
                let forge = Forge::new(root);
                match branch_owned.as_str() {
                    "agent/q" => {
                        crate::merge_queue::add(&forge, &owner, "r", &["agent/q".into()], true).unwrap();
                    }
                    "agent/rev" => {
                        forge.request_review(&owner, "r", "agent/rev", Some("look".into()), None).unwrap();
                    }
                    _ => {
                        forge.request_review(&owner, "r", "agent/thr", None, None).unwrap();
                        forge.review_thread(&owner, "r", "agent/thr", crate::review::Act::Open { anchor: None, body: "fix".into() }).unwrap();
                    }
                }
            }));
            let res = apply_in_main(&f.forge, &f.owner, "r", &[(full.clone(), sha.clone())]).unwrap();
            assert!(res["archived"].as_array().unwrap().is_empty(), "{branch}: {res}");
            let skipped = res["skipped"].as_array().unwrap();
            assert!(skipped.iter().any(|s| s["ref"] == full.as_str() && s["why"].as_str().unwrap_or("").contains(expected)), "{branch}: expected {expected} in {res}");
            assert!(git::resolve(&f.bare, &full).unwrap().as_deref() == Some(sha.as_str()), "{branch} stays live");
            assert!(archived_info(&f.bare, &full).unwrap().is_none(), "{branch} is not archived");
            assert!(BEFORE_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        }
    }

    #[test]
    fn in_main_fails_on_unreadable_sources_and_runs_one_scan_and_caches_patch_ids() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let _x = f.commit("agent/x", Some("main"), "x");
        assert!(main_lines(&f.bare, "refs/heads/not-there").is_err(), "main_lines failure is an error");
        // One scan at a time.
        let held = IN_MAIN_SCAN.lock().unwrap_or_else(|e| e.into_inner());
        let e = list_in_main(&f.forge, "r").unwrap_err();
        assert!(matches!(e, Error::Refused(ref v) if v["error"].as_str().unwrap_or("").contains("try again")), "{e:?}");
        drop(held);
        list_in_main(&f.forge, "r").unwrap();
        let main = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let a = main_patch_ids_cached(&f.bare, &main).unwrap();
        let b = main_patch_ids_cached(&f.bare, &main).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b), "main patch-ids cached by main commit");
        let main2 = f.commit_file("main", Some("main"), "m2.txt", "m2\n");
        let c = main_patch_ids_cached(&f.bare, &main2).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c), "a new main commit computes its own patch-ids");
        // Unreadable review list fails the list instead of looking empty.
        let bad = bare_commit(&f, "4b825dc642cb6eb9a060e54bf8d69288fbee4904", None, "bad review", None);
        bare_ref(&f, "refs/mf/reviews/999", &bad);
        let e = list_in_main(&f.forge, "r").unwrap_err();
        assert!(format!("{e:?}").to_lowercase().contains("review"), "{e:?}");
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "-d", "refs/mf/reviews/999"]).output().unwrap();
        assert!(o.status.success());
        // Unreadable database fails queued_refs_checked (while the old queued_refs stays empty).
        let db = f.forge.root.dir.join(crate::store::FILE);
        let bak = f.forge.root.dir.join("mf.db.bak");
        std::fs::rename(&db, &bak).unwrap();
        std::fs::create_dir(&db).unwrap();
        assert!(crate::merge_queue::queued_refs_checked(&f.forge.root, "r").is_err());
        assert!(crate::merge_queue::queued_refs(&f.forge.root, "r").is_empty());
        let e = list_in_main(&f.forge, "r").unwrap_err();
        assert!(format!("{e:?}").to_lowercase().contains("opening") || format!("{e:?}").to_lowercase().contains("mf.db"), "{e:?}");
        std::fs::remove_dir(&db).unwrap();
        std::fs::rename(&bak, &db).unwrap();
        list_in_main(&f.forge, "r").unwrap();
    }

    #[test]
    fn restoring_keeps_the_old_review_closed_and_does_not_revive_an_old_approval() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"alex\"]\n");
        let sha = f.commit("agent/x", Some("main"), "x");
        let full = "refs/heads/agent/x";
        f.note_on(&sha, full, "pass", 1, "2026-12-15T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/x", Some("look".into()), None).unwrap();
        f.forge.approve(&f.owner, "r", "agent/x").unwrap();
        assert_eq!(f.forge.status("r", "agent/x").unwrap()["approved"], true);
        archive_manual(&f.forge, &f.owner, "r", "agent/x", "old work").unwrap();
        restore_manual(&f.forge, &f.owner, "r", "agent/x").unwrap();
        let st = f.forge.status("r", "agent/x").unwrap();
        assert_eq!((st["approved"].as_bool(), st["requested"].as_bool(), st["verdict"].is_null()), (Some(false), Some(false), true), "{st}");
        assert!(f.forge.reviews(&f.bare, &sha).unwrap().is_empty(), "old approval does not count");
        let main = git::resolve(&f.bare, "refs/heads/main").unwrap();
        assert!(crate::review::reviews_for_head(&f.bare, full, &sha, main.as_deref()).unwrap().unwrap().is_empty());
        let all = crate::review::list(&f.bare).unwrap();
        let old = all.iter().find(|(_, _, d)| d.branch.as_deref() == Some(full)).unwrap();
        assert_eq!(old.2.closed.as_deref(), Some("archived"), "the old review stays closed");
        assert!(old.2.verdicts.iter().any(|v| v.verdict == "approve"), "verdict note kept");
        // It is not queued, and the queue board waits for a fresh review, not the old approval.
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full));
        assert!(crate::merge_queue::when_green_requests(&f.forge).unwrap().iter().all(|w| w.git_ref != full));
        let board = f.forge.queue(Some("r")).unwrap();
        let row = board.as_array().unwrap().iter().find(|b| b["ref"] == full).cloned().unwrap_or_else(|| panic!("restored branch missing from board: {board}"));
        assert_eq!(row["waiting_on"].as_str(), Some("review"), "{row}");
        assert_ne!(row["waiting_on"].as_str(), Some("merge"), "old approval did not make it ready: {row}");
        assert!(row["last_verdict"].is_null(), "the closed archived review's approval is not the board's last verdict: {row}");
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full));
        // Asking again opens a fresh review and works.
        f.forge.request_review(&f.owner, "r", "agent/x", Some("look again".into()), None).unwrap();
        let (_, _, doc) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(doc.closed.is_none(), "new request opens a fresh review");
        assert!(doc.verdicts.iter().any(|v| v.verdict == "request" && v.comments.as_deref() == Some("look again")), "{doc:?}");
        let cur = crate::review::reviews_for_head(&f.bare, full, &sha, main.as_deref()).unwrap().unwrap();
        assert!(cur.iter().any(|r| r.verdict == "request") && !cur.iter().any(|r| r.verdict == "approve"), "{cur:?}");
        let st = f.forge.status("r", "agent/x").unwrap();
        assert_eq!((st["approved"].as_bool(), st["requested"].as_bool()), (Some(false), Some(true)), "{st}");
    }


    #[test]
    fn a_second_archive_keeps_a_cleanup_that_keeps_failing_and_rows_block_restore_and_push() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        for (branch, step) in [("agent/stuck-asks", "asks"), ("agent/stuck-review", "review")] {
            let full = format!("refs/heads/{branch}");
            let _ = f.commit(branch, Some("main"), branch);
            f.forge.request_review(&f.owner, "r", branch, Some("look".into()), None).unwrap();
            *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some(step);
            let r = archive_manual(&f.forge, &f.owner, "r", branch, "stuck work").unwrap();
            assert!(r["cleanup_failures"].as_array().is_some(), "{r}");
            assert!(pending_cleanup(&f.forge, "r", &full).unwrap().is_some());
            // A lasting failure of this step: a second archive retries it, still fails, and keeps
            // the row; it says what still fails and keeps trying.
            *FAIL_CLEANUP_STEP_ALWAYS.lock().unwrap_or_else(|e| e.into_inner()) = Some(step);
            let r2 = archive_manual(&f.forge, &f.owner, "r", branch, "stuck work");
            assert!(r2.is_ok(), "{branch} {step}: {r2:?}");
            let r2 = r2.unwrap();
            assert!(r2["cleanup_failures"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str().unwrap_or("").contains(&format!("persistent failure in {step}")))), "{branch} {step}: {r2}");
            assert!(pending_cleanup(&f.forge, "r", &full).unwrap().is_some(), "{branch} {step}: row stands");
            let refusal = pending_cleanup_blocking_push(&f.forge.root.dir, "r", &full).unwrap_or_default();
            assert!(refusal.contains(&format!("persistent failure in {step}")), "{branch} {step}: {refusal}");
            let e = restore_manual(&f.forge, &f.owner, "r", branch).unwrap_err();
            assert!(format!("{e:?}").contains("unfinished archive cleanup") && format!("{e:?}").contains(&format!("persistent failure in {step}")), "{branch} {step}: {e:?}");
            assert_eq!(git::resolve(&f.bare, &full).unwrap(), None, "{branch} {step}: still archived");
            // The fault goes away: restore finishes the row and brings the branch back.
            *FAIL_CLEANUP_STEP_ALWAYS.lock().unwrap_or_else(|e| e.into_inner()) = None;
            restore_manual(&f.forge, &f.owner, "r", branch).unwrap();
            assert!(pending_cleanup(&f.forge, "r", &full).unwrap().is_none(), "{branch} {step}: restore cleared the row");
            assert!(git::resolve(&f.bare, &full).unwrap().is_some(), "{branch} {step}: restored");
            assert!(pending_cleanup_blocking_push(&f.forge.root.dir, "r", &full).is_none(), "{branch} {step}: no longer blocked");
            let (_, _, doc) = crate::review::of_branch(&f.bare, &full).unwrap().unwrap();
            assert_eq!(doc.closed.as_deref(), Some("archived"), "{branch} {step}: old review stays closed: {doc:?}");
        }
    }

    #[test]
    fn failed_cleanup_then_restore_finishes_it_and_the_queue_pass_leaves_the_restored_branch_alone() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/a", Some("main"), "a");
        let full = "refs/heads/agent/a";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("asks");
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap();
        assert!(r["cleanup_failures"].as_array().is_some(), "{r}");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_some());
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        // Restore finishes the pending cleanup while the branch is still absent, then restores.
        restore_manual(&f.forge, &f.owner, "r", "agent/a").unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "restore clears the pending cleanup");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()));
        // A fresh review on the restored branch is not touched by a later queue pass.
        f.forge.request_review(&f.owner, "r", "agent/a", Some("again".into()), None).unwrap();
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "{open:?}");
        crate::merge_queue::step(&f.forge).unwrap();
        let (_, _, after) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(after.closed.is_none(), "the queue pass must not clean a restored branch: {after:?}");
        assert!(after.verdicts.iter().any(|v| v.verdict == "request" && v.comments.as_deref() == Some("again")), "{after:?}");
        let rs = f.forge.review_show("r", "agent/a").unwrap();
        assert_eq!(rs["requested"].as_bool(), Some(true), "{rs}");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn failed_cleanup_then_a_new_push_queued_and_reviewed_is_not_touched_by_the_pass() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let old = f.commit("agent/a", Some("main"), "old");
        let full = "refs/heads/agent/a";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", Some("old look".into()), None).unwrap();
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("queue");
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap();
        assert!(r["cleanup_failures"].as_array().is_some(), "{r}");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_some());
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        // A new branch of the same name is pushed, reviewed and queued.
        let new = f.commit_file("agent/tmp-new", Some("main"), "new.txt", "new\n");
        f.git(&["checkout", "-q", "-B", "agent/a", &new]);
        f.publish("agent/a");
        assert_ne!(new, old);
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(new.as_str()));
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "queueing a new branch finishes the old cleanup first");
        f.forge.request_review(&f.owner, "r", "agent/a", Some("new look".into()), None).unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        let (_, _, doc) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(doc.closed.is_none(), "the new review stays open: {doc:?}");
        assert!(doc.verdicts.iter().any(|v| v.sha == new && v.verdict == "request" && v.comments.as_deref() == Some("new look")), "{doc:?}");
        let q = crate::merge_queue::load(&f.forge).unwrap();
        let e = q.iter().filter(|e| e.git_ref == full).max_by_key(|e| e.id).unwrap_or_else(|| panic!("new queue entry missing: {q:?}"));
        assert!(e.open(), "the new branch stays queued, not archived: {e:?}");
        assert_eq!(e.sha.as_deref(), Some(new.as_str()));
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(new.as_str()));
    }

    #[test]
    fn failed_review_cleanup_then_restore_does_not_revive_the_old_approval() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"alex\"]\n");
        let sha = f.commit("agent/a", Some("main"), "a");
        let full = "refs/heads/agent/a";
        f.note_on(&sha, full, "pass", 1, "2026-12-15T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        f.forge.approve(&f.owner, "r", "agent/a").unwrap();
        assert_eq!(f.forge.status("r", "agent/a").unwrap()["approved"], true);
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("review");
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap();
        assert!(r["cleanup_failures"].as_array().is_some(), "{r}");
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "the review step failed: {open:?}");
        // Restore finishes the pending review cleanup first; the old approval must not count.
        restore_manual(&f.forge, &f.owner, "r", "agent/a").unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "restore finished the pending cleanup");
        let (_, _, closed) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert_eq!(closed.closed.as_deref(), Some("archived"), "{closed:?}");
        let st = f.forge.status("r", "agent/a").unwrap();
        assert_eq!((st["approved"].as_bool(), st["requested"].as_bool()), (Some(false), Some(false)), "{st}");
        let main = git::resolve(&f.bare, "refs/heads/main").unwrap();
        assert!(crate::review::reviews_for_head(&f.bare, full, &sha, main.as_deref()).unwrap().unwrap().is_empty());
        crate::merge_queue::step(&f.forge).unwrap();
        let board = f.forge.queue(Some("r")).unwrap();
        let row = board.as_array().unwrap().iter().find(|b| b["ref"] == full).cloned().unwrap_or_else(|| panic!("restored branch missing: {board}"));
        assert_eq!(row["waiting_on"].as_str(), Some("review"), "old approval does not make it ready: {row}");
        // Asking again opens a fresh review with no old approval.
        f.forge.request_review(&f.owner, "r", "agent/a", Some("new".into()), None).unwrap();
        let st = f.forge.status("r", "agent/a").unwrap();
        assert_eq!((st["approved"].as_bool(), st["requested"].as_bool()), (Some(false), Some(true)), "{st}");
    }

    #[test]
    fn a_push_between_the_archive_move_and_cleanup_is_not_cleaned_away() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let old = f.commit("agent/a", Some("main"), "old");
        let full = "refs/heads/agent/a";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::set_branch_caller(&c, "r", full, "pusher", "old-pusher", Some("old-session"), false).unwrap();
        c.execute("INSERT OR REPLACE INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', ?1, ?2, 'alex', NULL, ?3)", rusqlite::params![full, old, crate::base::now()]).unwrap();
        let old_digest = "a".repeat(64);
        let old_action = crate::policy::merge_action("r", full, &old, &["f".into()], &old_digest);
        let old_merge = crate::merge_asks::Merge { git_ref: full.into(), sha: old.clone(), repo: "r".into(), digest: old_digest };
        crate::merge_asks::ask(&c, "alex", "alex", &old_action, &old_merge, "ask-old", b"n").unwrap();
        let new = f.commit_file("agent/tmp-new", Some("main"), "new.txt", "new\n");
        assert_ne!(new, old);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(Mutex::new(None));
        let _run = crate::ci_drain::LiveRun::add(&f.forge.root.dir, "r", &new, full, false, &Arc::clone(&stop), &Arc::clone(&cancelled), Arc::new(|| {}));
        let (bare, fullc, newc, root) = (f.bare.clone(), full.to_string(), new.clone(), f.forge.root.dir.clone());
        *BEFORE_CLEANUP.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", &fullc, &newc]).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            let rv = crate::base::Review {
                verdict: "request".into(), actor: "alex".into(), role: Role::Owner, on_behalf_of: None,
                sha: newc.clone(), at: crate::base::now(), comments: Some("new".into()), replaces: None, carried_from: None,
            };
            crate::review::record(&bare, &fullc, &rv).unwrap();
            let c = crate::store::open(&root).unwrap();
            c.execute(
                "INSERT INTO merge_queue (repo, git_ref, by, on_behalf_of, added, state, why, sha) VALUES ('r', ?1, 'alex', NULL, ?2, 'queued', 'new', ?3)",
                rusqlite::params![fullc, crate::base::now(), newc],
            ).unwrap();
            crate::store::set_branch_caller(&c, "r", &fullc, "pusher", "new-pusher", Some("new-session"), false).unwrap();
            c.execute("INSERT OR REPLACE INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', ?1, ?2, 'alex', NULL, ?3)", rusqlite::params![fullc, newc, crate::base::now()]).unwrap();
            let new_digest = "b".repeat(64);
            let new_action = crate::policy::merge_action("r", &fullc, &newc, &["f".into()], &new_digest);
            let new_merge = crate::merge_asks::Merge { git_ref: fullc.clone(), sha: newc.clone(), repo: "r".into(), digest: new_digest };
            crate::merge_asks::ask(&c, "bob", "alex", &new_action, &new_merge, "ask-new", b"n").unwrap();
        }));
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap();
        assert!(r["cleanup_failures"].is_null(), "{r}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::merge_asks::load(&c, "ask-old").unwrap().unwrap().ended.as_deref() == Some("withdrawn"), "the old ask ends");
        assert!(crate::merge_asks::load(&c, "ask-new").unwrap().unwrap().live(), "the new branch's ask stays live");
        let wg = crate::merge_queue::when_green_requests(&f.forge).unwrap();
        assert!(wg.iter().any(|w| w.git_ref == full && w.sha == new), "the new when-green request survives: {wg:?}");
        assert_eq!(crate::store::branch_caller(&c, "r", full, "pusher").unwrap(), Some(("new-pusher".into(), Some("new-session".into()))), "the new caller survives");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(new.as_str()), "the new push stays");
        assert!(!stop.load(Ordering::SeqCst), "the new push's live run is not cancelled");
        assert!(cancelled.lock().unwrap().is_none(), "the new push's live run is not touched");
        let q = crate::merge_queue::load(&f.forge).unwrap();
        let e_new = q.iter().filter(|e| e.git_ref == full).max_by_key(|e| e.id).unwrap_or_else(|| panic!("new queue entry missing: {q:?}"));
        assert_eq!(e_new.sha.as_deref(), Some(new.as_str()));
        assert!(e_new.open(), "the new queue entry stays open: {e_new:?}");
        assert!(q.iter().filter(|e| e.git_ref == full && e.id != e_new.id).all(|e| e.state == "archived"), "the old entry is archived: {q:?}");
        let (_, _, doc) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(doc.closed.is_none(), "the new review stays open: {doc:?}");
        assert!(doc.verdicts.iter().any(|v| v.sha == new && v.verdict == "request"), "{doc:?}");
    }

    #[test]
    fn pending_cleanup_is_written_before_the_move_and_dropped_when_nothing_moved() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/a", Some("main"), "a");
        let full = "refs/heads/agent/a";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-move");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap_err();
        assert!(format!("{e:?}").contains("stopped at before-move"), "{e:?}");
        assert_eq!(git::resolve(&f.bare, full).unwrap().as_deref(), Some(sha.as_str()), "nothing moved");
        assert!(archived_info(&f.bare, full).unwrap().is_none());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let stored: String = c.query_row("SELECT sha FROM archive_cleanup_pending WHERE repo = 'r' AND git_ref = ?1", [full], |r| r.get(0)).unwrap();
        assert_eq!(stored, sha, "the pending row names the commit before the move");
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "{open:?}");
        assert_eq!(pending_cleanup_blocking_push(&f.forge.root.dir, "r", full).as_deref(), Some("old work"), "a push of this name is refused while the row is pending");
        assert!(pending_cleanup_blocking_push(&f.forge.root.dir, "r", "refs/heads/agent/other").is_none(), "a name without a row is not slowed or refused");
        // The branch still stands at the pending row's commit: nothing moved, so the pass drops
        // the row without cleaning anything.
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "a row whose branch never moved is dropped");
        let (_, _, still_open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(still_open.closed.is_none(), "nothing is cleaned when nothing moved: {still_open:?}");
        let q = crate::merge_queue::load(&f.forge).unwrap();
        assert!(q.iter().find(|e| e.git_ref == full).is_some_and(|e| e.open()), "the queued branch is left alone: {q:?}");
    }

    #[test]
    fn pending_cleanup_survives_a_stop_after_the_move_and_before_the_audit() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/b", Some("main"), "b");
        let full = "refs/heads/agent/b";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/b".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/b", Some("look".into()), None).unwrap();
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-audit");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/b", "old work").unwrap_err();
        assert!(format!("{e:?}").contains("stopped at before-audit"), "{e:?}");
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None, "the branch moved");
        assert!(archived_info(&f.bare, full).unwrap().is_some());
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        assert!(!log.lines().any(|l| serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| v["event"] == "branch_archived" && v["ref"] == full)), "no audit line yet: {log}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let stored: String = c.query_row("SELECT sha FROM archive_cleanup_pending WHERE repo = 'r' AND git_ref = ?1", [full], |r| r.get(0)).unwrap();
        assert_eq!(stored, sha);
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "cleanup has not run yet: {open:?}");
        let row_at: String = c.query_row("SELECT at FROM archive_cleanup_pending WHERE repo = 'r' AND git_ref = ?1", [full], |r| r.get(0)).unwrap();
        drop(c);
        // The next queue pass finds the pending row, writes the missing audit line with the row's
        // actor, time and reason, cleans up, and clears it.
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none());
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let lines: Vec<serde_json::Value> = log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["event"] == "branch_archived" && v["ref"] == full).collect();
        assert_eq!(lines.len(), 1, "one audit line for the archive: {lines:?}");
        assert_eq!((lines[0]["actor"].as_str(), lines[0]["at"].as_str(), lines[0]["why"].as_str()), (Some("alex"), Some(row_at.as_str()), Some("old work")), "{:?}", lines[0]);
        // Finishing again never writes a second line for the same archive.
        let row = PendingCleanup { repo: "r".into(), git_ref: full.into(), sha: sha.clone(), why: "old work".into(), actor: "alex".into(), at: row_at.clone(), queue_max_id: 0, spool_max_id: 0, old_callers: "[]".into(), operation_id: String::new() };
        assert!(ensure_archive_audit(&f.bare, &row).unwrap().is_none(), "already audited");
        let (_, _, closed) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert_eq!(closed.closed.as_deref(), Some("archived"), "{closed:?}");
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full));
    }

    #[test]
    fn a_branch_left_unreadable_after_a_failed_delete_gets_one_audit_line_when_its_cleanup_is_finished() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/u", Some("main"), "u");
        let full = "refs/heads/agent/u";
        let row = mark_cleanup_pending(&f.forge, "r", full, &sha, "lost after delete", "alex").unwrap();
        // The move happened, then the branch could not be read: the archive ref and pending row
        // stay, with no audit line yet.
        assert!(matches!(archive_branch_detailed(&BareRefs::new(&f.bare), full, &sha).unwrap(), super::super::MoveOutcome::Moved(_)));
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        assert_eq!(git::resolve(&f.bare, &archived_ref(full, &sha).unwrap()).unwrap().as_deref(), Some(sha.as_str()));
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        assert!(!log.lines().any(|l| l.contains("branch_archived")), "no audit line yet: {log}");
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "the finisher clears the row");
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let lines: Vec<serde_json::Value> = log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["event"] == "branch_archived" && v["ref"] == full).collect();
        assert_eq!(lines.len(), 1, "exactly one audit line: {lines:?}");
        assert_eq!((lines[0]["actor"].as_str(), lines[0]["at"].as_str(), lines[0]["why"].as_str(), lines[0]["sha"].as_str()), (Some("alex"), Some(row.at.as_str()), Some("lost after delete"), Some(sha.as_str())), "{:?}", lines[0]);
        assert!(ensure_archive_audit(&f.bare, &row).unwrap().is_none());
        let (log2, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log2.lines().count(), log.lines().count(), "no second line for the same archive");
    }

    #[test]
    fn unreadable_branch_failure_is_recorded_and_returned_to_the_caller() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/unreadable", Some("main"), "work");
        let full = "refs/heads/agent/unreadable";
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("unreadable-after-move");
        let failure = archive_manual(&f.forge, &f.owner, "r", "agent/unreadable", "reason").unwrap_err();
        let Error::Refused(body) = failure else { panic!("expected a visible refusal") };
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("reading the branch failed") && message.contains("retry the archive"), "{message}");
        let blocked = pending_cleanup_blocking_push(&f.forge.root.dir, "r", full).unwrap();
        assert!(blocked.contains("reading the branch failed"), "{blocked}");
        let result = archive_manual(&f.forge, &f.owner, "r", "agent/unreadable", "retry").unwrap();
        assert_eq!(result["sha"], sha);
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none());
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("branch_archived") && l.contains("agent/unreadable")).count(), 1);
    }

    #[test]
    fn queue_pass_limits_audit_retries_and_later_finishes_the_cleanup() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        f.commit("agent/locked-audit", Some("main"), "work");
        let full = "refs/heads/agent/locked-audit";
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-audit");
        assert!(archive_manual(&f.forge, &f.owner, "r", "agent/locked-audit", "reason").is_err());
        let lock = f.bare.join("refs/mf/audit.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, b"locked").unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        let failure = pending_cleanup_blocking_push(&f.forge.root.dir, "r", full).unwrap();
        assert!(failure.contains("3 tries"), "{failure}");
        std::fs::remove_file(lock).unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none());
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("branch_archived") && l.contains("agent/locked-audit")).count(), 1);
    }

    #[test]
    fn retry_reports_the_pending_archive_not_an_older_audited_version() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let old = f.commit("agent/retry", Some("main"), "old");
        archive_manual(&f.forge, &f.owner, "r", "agent/retry", "old reason").unwrap();
        let new = f.commit("agent/retry", Some("main"), "new");
        assert_ne!(old, new);
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-audit");
        assert!(archive_manual(&f.forge, &f.owner, "r", "agent/retry", "new reason").is_err());
        let result = archive_manual(&f.forge, &f.owner, "r", "agent/retry", "retry").unwrap();
        assert_eq!(result["sha"], new);
        assert_eq!(result["archived"], archived_ref("refs/heads/agent/retry", &new).unwrap());
        assert_eq!(result["why"], "new reason");
    }

    #[test]
    fn missing_restore_audit_does_not_hide_the_next_archive_at_the_same_commit() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/missing-restore", Some("main"), "same");
        let full = "refs/heads/agent/missing-restore";
        archive_manual(&f.forge, &f.owner, "r", "agent/missing-restore", "first").unwrap();
        let audit_head = git::resolve(&f.bare, crate::audit::AUDIT_REF).unwrap().unwrap();
        let bad_audit = bare_commit(&f, "4b825dc642cb6eb9a060e54bf8d69288fbee4904", None, "bad audit", None);
        bare_ref(&f, crate::audit::AUDIT_REF, &bad_audit);
        restore_manual(&f.forge, &f.owner, "r", "agent/missing-restore").unwrap();
        bare_ref(&f, crate::audit::AUDIT_REF, &audit_head);
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-audit");
        assert!(archive_manual(&f.forge, &f.owner, "r", "agent/missing-restore", "second").is_err());
        finish_pending_cleanup_for(&f.forge, "r", full).unwrap();
        let info = archived_info(&f.bare, full).unwrap().unwrap();
        assert_eq!(info.current.sha, sha);
        assert_eq!(info.current.why.as_deref(), Some("second"));
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let lines: Vec<_> = log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["ref"] == full && v["event"] == "branch_archived").collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    #[test]
    fn archiving_restoring_and_archiving_again_at_the_same_commit_writes_a_second_audit_line_once() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/again", Some("main"), "again");
        let full = "refs/heads/agent/again";
        archive_manual(&f.forge, &f.owner, "r", "agent/again", "first reason").unwrap();
        restore_manual(&f.forge, &f.owner, "r", "agent/again").unwrap();
        let maint = p128("maint", Role::Owner, None, false, false, None);
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-audit");
        let e = archive_manual(&f.forge, &maint, "r", "agent/again", "second reason").unwrap_err();
        assert!(format!("{e:?}").contains("stopped at before-audit"), "{e:?}");
        let row = pending_cleanup_rows(&f.forge, "r", full).unwrap().into_iter().next().expect("pending row");
        assert_eq!((row.actor.as_str(), row.why.as_str()), ("maint", "second reason"), "{row:?}");
        let relevant = |log: &str| -> Vec<serde_json::Value> {
            log.lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v["ref"] == full && matches!(v["event"].as_str(), Some("branch_archived" | "branch_restored")))
                .collect()
        };
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let before = relevant(&log);
        assert_eq!(before.iter().map(|v| v["event"].as_str().unwrap()).collect::<Vec<_>>(), ["branch_archived", "branch_restored"], "{before:?}");
        assert_eq!(before[0]["why"], "first reason", "{before:?}");
        // The next queue pass sees the second archive is the one after the restore and writes its line.
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "finisher clears the row");
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let after = relevant(&log);
        assert_eq!(after.iter().map(|v| v["event"].as_str().unwrap()).collect::<Vec<_>>(), ["branch_archived", "branch_restored", "branch_archived"], "{after:?}");
        let second = after.last().unwrap();
        assert_eq!(second["sha"], sha.as_str(), "{second}");
        assert_eq!(second["archived"], archived_ref(full, &sha).unwrap().as_str(), "{second}");
        assert_eq!((second["actor"].as_str(), second["at"].as_str(), second["why"].as_str()), (Some("maint"), Some(row.at.as_str()), Some("second reason")), "{second}");
        let count = log.lines().count();
        assert!(ensure_archive_audit(&f.bare, &row).unwrap().is_none(), "already audited");
        let (log2, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log2.lines().count(), count, "finishing again adds no line");
    }

    #[test]
    fn a_failed_append_for_a_second_archive_at_the_same_commit_is_finished_with_that_archives_details() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/again", Some("main"), "again");
        let full = "refs/heads/agent/again";
        archive_manual(&f.forge, &f.owner, "r", "agent/again", "first reason").unwrap();
        restore_manual(&f.forge, &f.owner, "r", "agent/again").unwrap();
        let audit_head = git::resolve(&f.bare, crate::audit::AUDIT_REF).unwrap().unwrap();
        // Break the audit ref (a valid commit with no audit.jsonl) so the second archive's
        // append fails after its branch has moved.
        let bad_audit = bare_commit(&f, "4b825dc642cb6eb9a060e54bf8d69288fbee4904", None, "bad audit", None);
        bare_ref(&f, crate::audit::AUDIT_REF, &bad_audit);
        let maint = p128("maint", Role::Owner, None, false, false, None);
        let r = archive_manual(&f.forge, &maint, "r", "agent/again", "second reason").unwrap();
        assert!(r["cleanup_failures"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str().unwrap_or("").contains("recording the archive audit"))), "{r}");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_some(), "the row stays after a failed append");
        let row = pending_cleanup_rows(&f.forge, "r", full).unwrap().into_iter().next().expect("pending row");
        assert_eq!((row.actor.as_str(), row.why.as_str()), ("maint", "second reason"), "{row:?}");
        // The audit is readable again; the finisher writes the missing line before cleanup.
        bare_ref(&f, crate::audit::AUDIT_REF, &audit_head);
        crate::merge_queue::step(&f.forge).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "finisher clears the row");
        let (log, _) = crate::audit::read(&f.bare).unwrap();
        let events: Vec<serde_json::Value> = log
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["ref"] == full && matches!(v["event"].as_str(), Some("branch_archived" | "branch_restored")))
            .collect();
        assert_eq!(events.iter().map(|v| v["event"].as_str().unwrap()).collect::<Vec<_>>(), ["branch_archived", "branch_restored", "branch_archived"], "{events:?}");
        let second = events.last().unwrap();
        assert_eq!(second["sha"], sha.as_str(), "{second}");
        assert_eq!((second["actor"].as_str(), second["at"].as_str(), second["why"].as_str()), (Some("maint"), Some(row.at.as_str()), Some("second reason")), "{second}");
        let count = log.lines().count();
        assert!(ensure_archive_audit(&f.bare, &row).unwrap().is_none());
        let (log2, _) = crate::audit::read(&f.bare).unwrap();
        assert_eq!(log2.lines().count(), count, "finishing again adds no line");
    }

    #[test]
    fn pending_cleanup_survives_a_stop_after_the_audit_and_a_second_archive_finishes_it() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let sha = f.commit("agent/c", Some("main"), "c");
        let full = "refs/heads/agent/c";
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/c".into()], true).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/c", Some("look".into()), None).unwrap();
        *STOP_ARCHIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some("before-cleanup");
        let e = archive_manual(&f.forge, &f.owner, "r", "agent/c", "old work").unwrap_err();
        assert!(format!("{e:?}").contains("stopped at before-cleanup"), "{e:?}");
        assert_eq!(git::resolve(&f.bare, full).unwrap(), None);
        let a = last_audit(&f.bare, "branch_archived");
        assert_eq!((a["ref"].as_str(), a["sha"].as_str(), a["why"].as_str()), (Some(full), Some(sha.as_str()), Some("old work")), "{a}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let stored: String = c.query_row("SELECT sha FROM archive_cleanup_pending WHERE repo = 'r' AND git_ref = ?1", [full], |r| r.get(0)).unwrap();
        assert_eq!(stored, sha);
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "cleanup has not run yet: {open:?}");
        let r2 = archive_manual(&f.forge, &f.owner, "r", "agent/c", "old work").unwrap();
        assert_eq!((r2["already_archived"].as_bool(), r2["cleanup_failures"].is_null()), (Some(true), true), "{r2}");
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none());
        let (_, _, closed) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert_eq!(closed.closed.as_deref(), Some("archived"), "{closed:?}");
        assert!(!crate::merge_queue::queued_refs(&f.forge.root, "r").contains(full));
    }


    #[test]
    fn failed_cleanup_then_request_review_finishes_old_cleanup_before_opening_a_new_one() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let old = f.commit("agent/a", Some("main"), "old");
        let full = "refs/heads/agent/a";
        f.forge.request_review(&f.owner, "r", "agent/a", Some("old look".into()), None).unwrap();
        *FAIL_CLEANUP_STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some("review");
        let r = archive_manual(&f.forge, &f.owner, "r", "agent/a", "old work").unwrap();
        assert!(r["cleanup_failures"].as_array().is_some(), "{r}");
        let (_, _, open) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(open.closed.is_none(), "the review step failed: {open:?}");
        let new = f.commit_file("agent/tmp-new", Some("main"), "new.txt", "new\n");
        assert_ne!(new, old);
        f.git(&["checkout", "-q", "-B", "agent/a", &new]);
        f.publish("agent/a");
        f.forge.request_review(&f.owner, "r", "agent/a", Some("new look".into()), None).unwrap();
        assert!(pending_cleanup(&f.forge, "r", full).unwrap().is_none(), "requesting review finishes the old cleanup first");
        let all = crate::review::list(&f.bare).unwrap();
        let docs: Vec<_> = all.iter().filter(|(_, _, d)| d.branch.as_deref() == Some(full)).collect();
        assert!(docs.iter().any(|(_, _, d)| d.closed.as_deref() == Some("archived") && d.verdicts.iter().any(|v| v.sha == old)), "the old review is closed: {docs:?}");
        let (_, _, current) = crate::review::of_branch(&f.bare, full).unwrap().unwrap();
        assert!(current.closed.is_none(), "{current:?}");
        assert!(current.verdicts.iter().all(|v| v.sha == new), "the new review has no old verdicts: {current:?}");
        assert!(current.verdicts.iter().any(|v| v.verdict == "request" && v.comments.as_deref() == Some("new look")), "{current:?}");
        let st = f.forge.status("r", "agent/a").unwrap();
        assert_eq!((st["approved"].as_bool(), st["requested"].as_bool()), (Some(false), Some(true)), "{st}");
    }

    #[test]
    fn in_main_names_a_branch_whose_objects_are_broken_as_unchecked_and_keeps_going() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _good = commit_at(&f, "agent/good", &base, "good.txt", "good\n", now - 250);
        main_at(&f, "good.txt", "good\n", "good main", now - 200);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let remove_object = |oid: &str| {
            let p = f.bare.join("objects").join(&oid[..2]).join(&oid[2..]);
            assert!(p.is_file(), "loose object {oid} missing at {}", p.display());
            std::fs::remove_file(&p).unwrap();
        };
        // A recent branch whose commit's tree object is gone: its own-diff check fails.
        let bad_tree = commit_at(&f, "agent/bad-tree", &base, "bt.txt", "bt\n", now - 100);
        crate::store::set_branch_caller(&c, "r", "refs/heads/agent/bad-tree", "pusher", "alex", None, false).unwrap();
        let tree = String::from_utf8_lossy(&std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-parse", &format!("{bad_tree}^{{tree}}")]).output().unwrap().stdout).trim().to_string();
        remove_object(&tree);
        // A recent branch whose changed blob is gone: tree comparison works, patch-id fails.
        let bad_blob = commit_at(&f, "agent/bad-blob", &base, "bb.txt", "bb\n", now - 100);
        crate::store::set_branch_caller(&c, "r", "refs/heads/agent/bad-blob", "pusher", "alex", None, false).unwrap();
        let blob = String::from_utf8_lossy(&std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-parse", &format!("{bad_blob}:bb.txt")]).output().unwrap().stdout).trim().to_string();
        remove_object(&blob);
        let list = list_in_main(&f.forge, "r").unwrap();
        let rows = list["branches"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["branch"] == "agent/good"), "the scan continues past broken branches: {list}");
        let un = list["unchecked"].as_array().unwrap();
        for b in ["agent/bad-tree", "agent/bad-blob"] {
            let row = un.iter().find(|u| u["branch"] == b).unwrap_or_else(|| panic!("{b} not named unchecked: {list}"));
            assert!(row["why"].as_str().unwrap().starts_with("could not be checked:"), "{row}");
        }
        assert!(rows.iter().all(|r| r["branch"] != "agent/bad-tree" && r["branch"] != "agent/bad-blob"), "{list}");
    }

    #[test]
    fn in_main_reports_a_last_pushed_failure_as_unchecked_and_keeps_going() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        let now = chrono::Utc::now().timestamp();
        let base = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
        let _good = commit_at(&f, "agent/good", &base, "good.txt", "good\n", now - 250);
        main_at(&f, "good.txt", "good\n", "good main", now - 200);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DROP TABLE branch_callers; CREATE TABLE branch_callers (repo TEXT NOT NULL)").unwrap();
        let list = list_in_main(&f.forge, "r").unwrap();
        let un = list["unchecked"].as_array().unwrap();
        let row = un.iter().find(|u| u["branch"] == "agent/good").unwrap_or_else(|| panic!("last_pushed failure became an unchecked line: {list}"));
        assert!(row["why"].as_str().unwrap().starts_with("could not be checked:"), "{row}");
    }

    #[test]
    fn in_main_checks_the_merge_base_before_computing_a_patch_id_for_unrelated_history() {
        let _serial = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let f = crate::testfx::fx();
        f.git(&["checkout", "-q", "--orphan", "agent/orphan"]);
        std::fs::write(f.d.path().join("w/orphan.txt"), "orphan\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "orphan"]);
        f.publish("agent/orphan");
        let list = list_in_main(&f.forge, "r").unwrap();
        let un = list["unchecked"].as_array().unwrap();
        let orphan = un.iter().find(|u| u["branch"] == "agent/orphan").unwrap_or_else(|| panic!("orphan unchecked missing: {list}"));
        let why = orphan["why"].as_str().unwrap();
        assert!(why.contains("no merge base") && why.contains("unrelated"), "says plainly there is no merge base: {why}");
        assert!(!why.contains("merge-tree"), "merge-base is checked before merge-tree: {why}");
    }
}
