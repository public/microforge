//! What keeps an LFS GC pass and the writers of the store (an upload, an import) off each other's
//! keys without a lock that either holds over the network (mf-7ljf). Two tables in mf.db, and
//! every exchange one short write transaction:
//!
//!   lfs_written (seq, hash, at)         a writer's "I am putting this hash, or counting on it"
//!   lfs_deleting (id, hash, key, pass, at)  a pass's mark: "I am deleting this key"
//!
//! A writer registers its hash ([`register`]) before its first PUT, and before it reads that a
//! holder exists and so skips the put. A pass, right before each DELETE, in one transaction checks
//! that no row protects the hash and marks the key ([`Pass::mark`]); the DELETE itself is sent
//! once ([`OneTry`]), outside any transaction, and the mark goes only when the store has answered it with success.
//!
//! Why nothing recorded or just uploaded is lost. A register R and a mark M of one hash are both
//! write transactions, so one is before the other:
//!
//! - R before M: M sees R's row and keeps the key: its seq is past the pass's watermark (read
//!   before the pass listed or read anything) when R came after the pass started, and otherwise
//!   it is younger than [`WRITTEN_KEEP`]. What the store's listing or modification times say,
//!   stale or lagging, does not matter.
//! - M before R: R sees the mark and waits for it to go, that is for the DELETE's answer, so the
//!   writer's PUT comes after the delete. A DELETE that did not succeed, or a pass killed in the
//!   middle of one, leaves its mark, and writers of that hash are refused until [`MARK_SETTLE`]
//!   has passed.
//!
//! An upload that skips its put registers and then reads the holders: if a pass drops the record
//! after that, the manifest's mark sees the row. A record is only dropped in the transaction that
//! also finds no row protecting it, so a manifest is never kept with no record to judge it by
//! again (but for a writer that comes in between, which records it itself). No chunk's PUT is ever
//! skipped because the store has the chunk.
//!
//! One hash stands for an object's manifest and its chunk: every object is one chunk now, whose
//! hash is the object's oid. A writer of a chunk with another hash (FastCDC's many) must register
//! each chunk's hash too, before its PUT.
//!
//! Not covered: a store that applies a DELETE later than [`MARK_SETTLE`] after a request it never
//! answered; and an mf older than this, which registers nothing (gc.lock, shared here and
//! exclusive there, keeps its passes and records apart from these, but its puts have only the
//! sweep's 24 h guard).

use crate::base::Error;
use crate::s3::OneTry;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a writer's row protects its hash in a pass that started after it. Longer than any
/// upload, and than an import, which records what it put only once its repo is in place.
pub const WRITTEN_KEEP: chrono::Duration = chrono::Duration::days(7);

/// How long a mark no live pass holds still counts: a DELETE that got no answer may yet be applied.
/// It counts from when the pass gave the DELETE up, which is at most 30 s after sending it
/// (`s3::Limits::one_try`): so a late delete is covered until 15 to 15.5 minutes after it was sent.
/// Nothing proves a store can't apply one later.
pub const MARK_SETTLE: chrono::Duration = chrono::Duration::minutes(15);

/// How long a writer waits for a mark to go (a DELETE is answered in well under this) before it
/// gives up. Well under git-lfs's activity timeout (30 s by default), past which its user sees "i/o
/// timeout" rather than our answer. A mark that cannot go within it is answered at once.
pub const MARK_WAIT: Duration = Duration::from_secs(10);
const MARK_POLL: Duration = Duration::from_millis(100);

/// mf.db's meta key for the pass whose marks [`marks_lock`] speaks for.
const PASS_META: &str = "lfs-gc-pass";

/// Held by a real pass (never a dry run) for as long as it runs: while it is held, the marks of
/// the pass mf.db names are live however old, so a stalled pass's mark does not expire under it.
pub fn marks_lock(root: &Path) -> PathBuf {
    root.join("lfs/gc-marks.lock")
}

fn pass_is_running(root: &Path) -> anyhow::Result<bool> {
    // A restored data root may have mf.db's marks and no lfs/ yet.
    std::fs::create_dir_all(root.join("lfs"))?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(marks_lock(root))?;
    match lock.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn stamp(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Register that this writer is putting `hash`, or counting on the store having it, once no live
/// delete mark is on it. Returns how long it waited for one; [`Error::Unavailable`] when a mark is
/// still there after `wait`, or at once when one cannot go by then.
pub fn register(root: &Path, hash: &str, wait: Duration) -> Result<Duration, Error> {
    let c = crate::store::open(root).map_err(Error::Internal)?;
    let began = std::time::Instant::now();
    let mut waited = false;
    loop {
        let settling = crate::store::in_transaction(&c, || try_register(root, &c, hash)).map_err(Error::Internal)?;
        let Some(Held { left, unheld }) = settling else {
            return Ok(if waited { began.elapsed() } else { Duration::ZERO });
        };
        // A mark no running pass holds goes only by settling.
        let spent = began.elapsed();
        if spent >= wait || unheld.to_std().is_ok_and(|u| u > wait - spent) {
            let minutes = (left.num_seconds().max(1) as u64).div_ceil(60);
            return Err(Error::Unavailable(format!("this object is being cleaned up; try again in {minutes} minute(s)")));
        }
        waited = true;
        #[cfg(test)]
        super::tests::at_mark_wait();
        std::thread::sleep(MARK_POLL);
    }
}

/// The live marks on a hash.
struct Held {
    /// The longest any of them has left to settle.
    left: chrono::Duration,
    /// The same, of those no running pass holds.
    unheld: chrono::Duration,
}

/// Inside one write transaction: add `hash`'s row, or say how long a live mark may still hold.
fn try_register(root: &Path, c: &Connection, hash: &str) -> anyhow::Result<Option<Held>> {
    let marks: Vec<(String, String)> = c
        .prepare_cached("SELECT pass, at FROM lfs_deleting WHERE hash = ?1")?
        .query_map([hash], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let now = chrono::Utc::now();
    if !marks.is_empty() {
        let current = crate::store::meta_get(c, PASS_META)?;
        let running = pass_is_running(root)?;
        let mut live: Option<Held> = None;
        for (pass, at) in marks {
            let settles = super::parse_time(&at)? + MARK_SETTLE - now;
            let held = running && current.as_deref() == Some(pass.as_str());
            if held || settles > chrono::Duration::zero() {
                let l = live.get_or_insert(Held { left: settles, unheld: chrono::Duration::zero() });
                l.left = l.left.max(settles);
                if !held {
                    l.unheld = l.unheld.max(settles);
                }
            }
        }
        if live.is_some() {
            return Ok(live);
        }
        // Settled: nothing is waiting for these any more.
        c.execute("DELETE FROM lfs_deleting WHERE hash = ?1", [hash])?;
    }
    // REPLACE, not an update: the row gets a new seq, past the watermark of a running pass.
    c.execute("INSERT OR REPLACE INTO lfs_written (hash, at) VALUES (?1, ?2)", params![hash, stamp(now)])?;
    Ok(None)
}

/// One pass's view of the two tables.
pub struct Pass {
    id: String,
    /// The last row written before this pass began: any later one protects its hash.
    watermark: i64,
    /// Rows from then on protect their hash (the pass's `now` less [`WRITTEN_KEEP`]).
    keep_from: String,
    /// The last mark whose DELETE succeeded, removed with the next write.
    done: Option<i64>,
}

impl Pass {
    /// Before the pass lists or reads anything. A dry run writes nothing.
    pub fn start(c: &Connection, now: chrono::DateTime<chrono::Utc>, dry_run: bool) -> anyhow::Result<Pass> {
        let id = hex::encode(rand::random::<[u8; 8]>());
        if !dry_run {
            crate::store::meta_set(c, PASS_META, Some(&id))?;
        }
        let watermark = c.query_row("SELECT COALESCE(MAX(seq), 0) FROM lfs_written", [], |r| r.get(0))?;
        Ok(Pass { id, watermark, keep_from: stamp(now - WRITTEN_KEEP), done: None })
    }

    /// The writers' rows that no longer protect anything, and the marks ended passes left that
    /// have settled.
    pub fn prune(&self, c: &Connection) -> anyhow::Result<()> {
        let rows: Vec<i64> = c
            .prepare("SELECT seq FROM lfs_written WHERE seq <= ?1 AND at < ?2")?
            .query_map(params![self.watermark, self.keep_from], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        super::gc_writes(c, &rows, |seq| {
            c.execute("DELETE FROM lfs_written WHERE seq = ?1 AND at < ?2", params![seq, self.keep_from])?;
            Ok(())
        })?;
        let settled = stamp(chrono::Utc::now() - MARK_SETTLE);
        let marks: Vec<i64> = c
            .prepare("SELECT id FROM lfs_deleting WHERE pass <> ?1 AND at < ?2")?
            .query_map(params![self.id, settled], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        super::gc_writes(c, &marks, |id| {
            c.execute("DELETE FROM lfs_deleting WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Whether a writer's row keeps `hash` from this pass.
    pub fn protects(&self, c: &Connection, hash: &str) -> anyhow::Result<bool> {
        let row: Option<i64> = c
            .prepare_cached("SELECT 1 FROM lfs_written WHERE hash = ?1 AND (seq > ?2 OR at >= ?3)")?
            .query_row(params![hash, self.watermark, self.keep_from], |r| r.get(0))
            .optional()?;
        Ok(row.is_some())
    }

    /// The last look before deleting `key`, and the mark that holds writers of `hash` off until
    /// the DELETE is answered, in one transaction: false, and nothing marked, when the key stays.
    fn mark(&mut self, c: &Connection, hash: &str, key: &str) -> anyhow::Result<Option<i64>> {
        crate::store::in_transaction(c, || {
            if let Some(id) = self.done {
                c.execute("DELETE FROM lfs_deleting WHERE id = ?1", [id])?;
            }
            // A recorded object's manifest, and its chunk, whose hash is its oid, stay.
            if self.protects(c, hash)? || crate::store::lfs_holders(c, hash)? > 0 {
                return Ok(None);
            }
            c.execute("INSERT INTO lfs_deleting (hash, key, pass, at) VALUES (?1, ?2, ?3, ?4)", params![hash, key, self.id, stamp(chrono::Utc::now())])?;
            Ok(Some(c.last_insert_rowid()))
        })
        .inspect(|_| self.done = None)
    }

    /// Delete the store's `key` unless something keeps it: whether it was deleted. It takes a
    /// [`OneTry`], so that the DELETE whose answer the mark waits for is the only one sent.
    pub fn delete(&mut self, c: &Connection, hash: &str, key: &str, store: &OneTry) -> anyhow::Result<bool> {
        #[cfg(test)]
        super::tests::in_pass(super::tests::Step::BeforeMark(key.to_string()));
        let Some(id) = self.mark(c, hash, key)? else { return Ok(false) };
        #[cfg(test)]
        super::tests::in_pass(super::tests::Step::Marked(key.to_string()));
        match store.delete(key) {
            Ok(()) => {
                self.done = Some(id);
                Ok(true)
            }
            Err(e) => {
                // No success: the store may apply it yet. The mark stays, settling from now.
                c.execute("UPDATE lfs_deleting SET at = ?1 WHERE id = ?2", params![stamp(chrono::Utc::now()), id])?;
                Err(e)
            }
        }
    }

    /// The last delete's mark goes.
    pub fn finish(&mut self, c: &Connection) -> anyhow::Result<()> {
        if let Some(id) = self.done.take() {
            c.execute("DELETE FROM lfs_deleting WHERE id = ?1", [id])?;
        }
        Ok(())
    }
}
