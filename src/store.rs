//! The server's own bookkeeping in one SQLite database, `<root>/mf.db` (mf-chb.1). Files read,
//! changed and written whole under an in-process mutex lose changes as soon as a second process
//! writes them too (the shell's `mf token` beside `mf serve`): a mint racing a revoke wrote the
//! old list back, and the revoked token worked again. Here every change is one transaction.
//!
//! Gate state (branches, CI and review notes, the repo audit) stays in git. Only processes on
//! the server's host open this file: across hosts SQLite's locks fail as flock does between
//! gVisor boxes, so anything elsewhere goes through mf's API.
//!
//! Tokens are here now. The first open imports users.toml once (recorded in `meta`), and the
//! file is left in place for a rollback's sake; this build never reads it again.

use crate::config::{Role, TokenEntry};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::Duration;

pub const FILE: &str = "mf.db";

/// The database, created and brought up to date if need be, with users.toml imported once.
pub fn open(root: &Path) -> Result<Connection> {
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let path = root.join(FILE);
    let fresh = !path.exists();
    let c = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
    if fresh {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    c.busy_timeout(Duration::from_secs(10))?;
    // The schema is set up once per process and file (the queue page opened the database several
    // times a request, and each open ran some thirty schema statements; a busy day made that most of
    // its time). Later opens only set this connection's own settings.
    static SET_UP: std::sync::Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> = std::sync::Mutex::new(None);
    if !fresh && SET_UP.lock().unwrap().as_ref().is_some_and(|s| s.contains(&path)) {
        c.pragma_update(None, "synchronous", "NORMAL")?;
        return Ok(c);
    }
    // Setting up a fresh database (WAL, the schema) while other connections do the same can be
    // refused at once as "database is locked", without waiting for the busy timeout: try again.
    let setup = || -> rusqlite::Result<()> {
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            c.pragma_update(None, "journal_mode", "WAL")?;
        }
        c.pragma_update(None, "synchronous", "NORMAL")?;
        c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tokens (
            sha256    TEXT PRIMARY KEY,
            user      TEXT NOT NULL,
            role      TEXT NOT NULL,
            agent     TEXT,
            repos     TEXT,
            expires   TEXT,
            created   TEXT NOT NULL,
            read_only INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         -- Which token minted each token minted over the API (hashes): its minter may revoke it.
         CREATE TABLE IF NOT EXISTS token_minters (token TEXT PRIMARY KEY, minter TEXT NOT NULL);
         -- When the merge queue first saw each failed batch run (mf-26o): its authors are told once,
         -- and the search waits claim_wait_s from then, across restarts.
         CREATE TABLE IF NOT EXISTS queue_failure_seen (repo TEXT NOT NULL, sha TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, sha));
         -- Each approved branch main has moved past, once per (ref, head, main) (mf-wbi.2): the
         -- owner is told once per main move, never again on every poll or restart.
         CREATE TABLE IF NOT EXISTS behind_main_seen (repo TEXT NOT NULL, git_ref TEXT NOT NULL, head TEXT NOT NULL, main TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, git_ref, head, main));
         -- The files a queued or review-waiting branch head was last told it conflicts with main on
         -- (mf-agda): told again only for a new conflict, and cleared once it merges cleanly.
         CREATE TABLE IF NOT EXISTS conflict_told (repo TEXT NOT NULL, git_ref TEXT NOT NULL, head TEXT NOT NULL, files TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, git_ref));
         -- Each approved green branch that was not queued and has been told (mf-wbi.4): the
         -- reviewers (or the passkey owners) hear once per head, never on every queue tick.
         CREATE TABLE IF NOT EXISTS merge_ready_seen (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, git_ref, sha));
         -- How long each passed run waited and then ran, apart (Alex, 2026-12-06): the queue page's
         -- estimates, from the repo's recent runs. main's runs (main = 1) are kept apart.
         CREATE TABLE IF NOT EXISTS run_times (repo TEXT NOT NULL, main INTEGER NOT NULL, wait_s INTEGER NOT NULL, run_s INTEGER NOT NULL, at INTEGER NOT NULL);
         -- Each job box's mean memory, MiB (mf-a0a): what the next box of the job reserves.
         CREATE TABLE IF NOT EXISTS job_memory (repo TEXT NOT NULL, job TEXT NOT NULL, mean_mb INTEGER NOT NULL, at INTEGER NOT NULL);
         -- Each branch head told its CI result once (mf-wbi.3): the current head only, never a moved one.
         CREATE TABLE IF NOT EXISTS ci_finished_seen (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, git_ref, sha));
         CREATE TABLE IF NOT EXISTS spool (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            repo         TEXT NOT NULL,
            git_ref      TEXT NOT NULL,
            sha          TEXT NOT NULL,
            pushed_by    TEXT NOT NULL,
            on_behalf_of TEXT,
            added        TEXT NOT NULL,
            claimed_by   TEXT,
            first_at     INTEGER
         );
         CREATE TABLE IF NOT EXISTS counters (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS mints (user TEXT NOT NULL, at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pins (
            repo    TEXT NOT NULL,
            package TEXT NOT NULL,
            version TEXT NOT NULL,
            by      TEXT NOT NULL,
            at      TEXT NOT NULL,
            PRIMARY KEY (repo, package, version)
         );
         CREATE TABLE IF NOT EXISTS package_gone (rel TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS package_fetched (repo TEXT NOT NULL, package TEXT NOT NULL, version TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, package, version));
         CREATE TABLE IF NOT EXISTS package_expired (repo TEXT NOT NULL, package TEXT NOT NULL, version TEXT NOT NULL, at INTEGER NOT NULL, replaced_by TEXT, PRIMARY KEY (repo, package, version));
         CREATE TABLE IF NOT EXISTS package_deleted (repo TEXT NOT NULL, package TEXT NOT NULL, version TEXT NOT NULL, commit_sha TEXT NOT NULL, PRIMARY KEY (repo, package, version));
         CREATE TABLE IF NOT EXISTS package_hashes (key TEXT PRIMARY KEY, size INTEGER NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS workers (id TEXT PRIMARY KEY, beat INTEGER NOT NULL, serve TEXT);
         CREATE TABLE IF NOT EXISTS passkeys (
            id         TEXT PRIMARY KEY,
            user       TEXT NOT NULL,
            x          BLOB NOT NULL,
            y          BLOB NOT NULL,
            sign_count INTEGER NOT NULL,
            name       TEXT NOT NULL,
            created    TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS passkey_codes (
            code      TEXT PRIMARY KEY,
            user      TEXT NOT NULL,
            challenge BLOB NOT NULL,
            expires   INTEGER NOT NULL,
            used      INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS signin_challenges (
            id        TEXT PRIMARY KEY,
            challenge BLOB NOT NULL,
            expires   INTEGER NOT NULL,
            used      INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS sessions (
            sha256  TEXT PRIMARY KEY,
            user    TEXT NOT NULL,
            passkey TEXT NOT NULL,
            created INTEGER NOT NULL,
            expires INTEGER NOT NULL
         );
         -- One challenge per signing (mf-elq1), for one request as it read then.
         CREATE TABLE IF NOT EXISTS approval_challenges (
            id       TEXT PRIMARY KEY,
            approval TEXT NOT NULL,
            action   TEXT NOT NULL,
            nonce    BLOB NOT NULL,
            expires  INTEGER NOT NULL,
            used     INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS approvals (
            id       TEXT PRIMARY KEY,
            user     TEXT NOT NULL,
            action   TEXT NOT NULL,
            asked_by TEXT NOT NULL,
            nonce    BLOB NOT NULL,
            state    TEXT NOT NULL,
            created  INTEGER NOT NULL,
            expires  INTEGER NOT NULL,
            cred     TEXT,
            cdj      BLOB,
            ad       BLOB,
            sig      BLOB,
            decided  INTEGER
         );
         -- A node's recent CI box failures (mf-30k): when each was, and since when the node is
         -- suspect (NULL: not). JSON times, so the score outlives a restart of mf.
         CREATE TABLE IF NOT EXISTS node_health (
            node          TEXT PRIMARY KEY,
            failures      TEXT NOT NULL,
            suspect_since INTEGER
         );
         CREATE TABLE IF NOT EXISTS remote_jobs (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            profile    TEXT NOT NULL,
            repo       TEXT NOT NULL,
            sha        TEXT NOT NULL,
            git_ref    TEXT NOT NULL,
            job        TEXT NOT NULL,
            run        INTEGER NOT NULL,
            script     TEXT NOT NULL,
            env        TEXT NOT NULL,
            timeout_s  INTEGER NOT NULL,
            log        TEXT NOT NULL,
            state      TEXT NOT NULL,
            claimed_by TEXT,
            claimed_at INTEGER,
            beat       INTEGER,
            exit_code  INTEGER,
            timed_out  INTEGER,
            why        TEXT,
            created    INTEGER NOT NULL
         );
         -- Each start of a job's box (mf-pxkb, for mf-pg06.17 to show): what it came to, how mf
         -- learned it (wicket's message, wicket's state when asked, the box's own status, a
         -- deadline), whether the box had fetched its payload, and wicket's status and cause.
         CREATE TABLE IF NOT EXISTS start_attempts (
            repo     TEXT NOT NULL,
            run      INTEGER NOT NULL,
            job      TEXT NOT NULL,
            attempt  INTEGER,
            seq      INTEGER NOT NULL,
            box_run  TEXT,
            node     TEXT,
            at       INTEGER NOT NULL,
            fetched  INTEGER NOT NULL,
            came_to  TEXT NOT NULL,
            learned  TEXT NOT NULL,
            status   TEXT,
            cause    TEXT,
            fields   TEXT,
            PRIMARY KEY (repo, run, job, seq)
         );
         -- How long a job's passes ran (mf-pg06.8), for the usual time said of a running one: see job_time_add.
         CREATE TABLE IF NOT EXISTS job_times (
            repo TEXT NOT NULL, job TEXT NOT NULL, github INTEGER NOT NULL, ran_s INTEGER NOT NULL, at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS job_times_job ON job_times (repo, job);
         -- The boxes mf spawned and has not seen end (mf-vgm): a restart adopts the ones wicket
         -- still runs, so a deploy needn't cut CI off. `secret` is the feed's slot, and `run_id`
         -- is wicket's run of the child.
         CREATE TABLE IF NOT EXISTS spawn_boxes (
            secret     TEXT PRIMARY KEY,
            worker     TEXT NOT NULL,
            run_id     TEXT NOT NULL,
            repo       TEXT NOT NULL,
            git_ref    TEXT NOT NULL,
            sha        TEXT NOT NULL,
            run        INTEGER NOT NULL,
            job        TEXT NOT NULL,
            log        TEXT NOT NULL,
            timeout_s  INTEGER NOT NULL,
            started    INTEGER NOT NULL,
            dir        TEXT NOT NULL,
            tarball    TEXT,
            result     TEXT,
            out        TEXT,
            job_box    INTEGER NOT NULL
         );",
        )
    };
    retry_busy(setup).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spool", "first_at", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS main_failure (repo TEXT NOT NULL, key TEXT NOT NULL, issue TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (repo, key))")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS issue_ci (repo TEXT NOT NULL, git_ref TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (repo, git_ref))")).with_context(|| format!("setting up {}", path.display()))?;
    // Beads notices that must survive a restart (mf-vz3g): a merge row written on the merge
    // path, and the merge comment, close and "left open because" comment it becomes. A row is
    // removed once delivered (or finally refused); rows older than seven days expire with a log.
    retry_busy(|| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS issue_outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                kind TEXT NOT NULL,
                key TEXT NOT NULL,
                issue TEXT,
                git_ref TEXT,
                sha TEXT,
                actor TEXT,
                previous_main TEXT,
                text TEXT,
                branch_named INTEGER NOT NULL DEFAULT 0,
                at INTEGER NOT NULL,
                UNIQUE (repo, kind, key)
             )",
        )
    })
    .with_context(|| format!("setting up {}", path.display()))?;
    // Flaky tests counted over time (mf-wqy.1): one row per test per repo, how many runs it
    // passed only on retry, its total retries, and where/when it was last seen.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS flaky_tests (repo TEXT NOT NULL, test TEXT NOT NULL, file TEXT, line INTEGER, count INTEGER NOT NULL, retries INTEGER NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL, last_run INTEGER NOT NULL, last_job TEXT NOT NULL, PRIMARY KEY (repo, test))")).with_context(|| format!("setting up {}", path.display()))?;
    // Quarantined tests (mf-wqy.2): a test that fails on main (or an owner marks) warns instead
    // of failing CI until it passes on main again. One row per test per repo, keyed also by its
    // JUnit classname (nextest's binary/crate: test names repeat across binaries), with since-when,
    // how often and where it last failed, why, and the Beads issue that tracks it.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS quarantined_tests (repo TEXT NOT NULL, test TEXT NOT NULL, classname TEXT NOT NULL DEFAULT '', file TEXT, line INTEGER, since INTEGER NOT NULL, last_at INTEGER NOT NULL, count INTEGER NOT NULL DEFAULT 0, last_run INTEGER, last_job TEXT, source TEXT NOT NULL, reason TEXT, issue TEXT, actor TEXT, PRIMARY KEY (repo, classname, test))")).with_context(|| format!("setting up {}", path.display()))?;
    // When a mark was set in milliseconds (mf-v7q1): a taken-over pass lifts a mark only if its
    // run started after the mark was set; older rows fall back to since * 1000.
    retry_busy(|| add_column(&c, "quarantined_tests", "since_ms", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    // Clean passes of quarantined tests by a branch or queue candidate's run (mf-v7q1), keyed by
    // the tree and tied to the run and job main takes over; used or pruned with the run's logs.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS clean_passes (repo TEXT NOT NULL, tree TEXT NOT NULL, run INTEGER NOT NULL, job TEXT NOT NULL, classname TEXT NOT NULL DEFAULT '', test TEXT NOT NULL, started_ms INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, tree, run, job, classname, test))")).with_context(|| format!("setting up {}", path.display()))?;
    // The number of tests last reported by a passing main run of each job (mf-wqy.2 review):
    // a truncated report (fail-fast) may not convert quarantined failures to a pass.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS main_test_counts (repo TEXT NOT NULL, job TEXT NOT NULL, tests INTEGER NOT NULL, run INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, job))")).with_context(|| format!("setting up {}", path.display()))?;
    // A job attempt's MF_MARK (mf-h97j), by its log, for its end and a restart's adoption.
    retry_busy(|| crate::marks::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    // A job's prior failures (mf-zgot): what MF_PRIOR_FAILURES and MF_BISECT come from.
    retry_busy(|| crate::prior_failures::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    // Branch events for `mf watch` (mf-83s): stored in id order so a watcher that dropped
    // resumes from its Last-Event-ID and gets what it missed in between.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS watch_events (id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, git_ref TEXT NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL, at TEXT NOT NULL)")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| c.execute_batch("CREATE INDEX IF NOT EXISTS watch_events_repo ON watch_events (repo, id)")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spool", "scheduled", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    // How many restarts have put the row's run back (mf-w82b): a cap, and its place in line.
    retry_busy(|| add_column(&c, "spool", "requeues", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    // A start attempt's wicket fields (mf-pg06.17), on a table mf-pxkb made without them.
    retry_busy(|| add_column(&c, "start_attempts", "fields", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    // The job attempt of the note this box's attempt belongs to (mf-ediz): boxes of an earlier
    // job attempt must not lend it their node. NULL for rows recorded before it.
    retry_busy(|| add_column(&c, "start_attempts", "attempt", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    // How many times the row's run ended in an error mf caused and was put back (mf-my3c).
    retry_busy(|| add_column(&c, "spool", "failures", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    // When a put-back row may be taken again, unix seconds (mf-61nw); NULL: at once.
    retry_busy(|| add_column(&c, "spool", "not_before", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    // A merge queue candidate's ref, for its run's warm directories (mf-9yp).
    retry_busy(|| add_column(&c, "spool", "candidate", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spool", "lineage", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "remote_jobs", "low", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    // A runner job's claim (mf-g9fu): the id its runner sent with it, so a repeat of a claim whose
    // answer was lost gets the same job; and when its runner first said it was on it (a beat, a
    // log), after which it is never handed out again.
    retry_busy(|| add_column(&c, "remote_jobs", "claim_id", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    // Jobs already claimed when the column comes (by the build before, which records no start:
    // the deploy job of the deploy bringing this in, say) count as started: their runner may
    // have cloned and be running them, so they are never handed back. The column is the mark that
    // this was done, so both are one transaction: an open stopped between them adds neither, and
    // two opening at once take turns.
    retry_busy(|| {
        let had_started = || c.query_row("SELECT COUNT(*) FROM pragma_table_info('remote_jobs') WHERE name = 'started'", [], |r| r.get::<_, i64>(0)).map(|n| n > 0);
        // Looked at first without the write lock: an up-to-date database must open while
        // another process holds it (mf-zz6b), a push's hook above all.
        if had_started()? {
            return Ok(());
        }
        c.execute_batch("BEGIN IMMEDIATE")?;
        let r = (|| {
            if !had_started()? {
                c.execute_batch("ALTER TABLE remote_jobs ADD COLUMN started INTEGER")?;
                c.execute("UPDATE remote_jobs SET started = COALESCE(beat, claimed_at, created) WHERE state = 'claimed' AND started IS NULL", [])?;
            }
            Ok(())
        })();
        match r {
            Ok(()) => c.execute_batch("COMMIT"),
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    })
    .with_context(|| format!("setting up {}", path.display()))?;
    // The LFS objects each repo holds (mf-1l2.1): the store has them all, its own copies are
    // canonical, and a repo serves only the oids recorded for it. `seen` is when a GC pass last
    // found a ref reaching the object (mf-1l2.6), so the grace runs from its upload until then.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS lfs_objects (repo TEXT NOT NULL, oid TEXT NOT NULL, size INTEGER NOT NULL, added TEXT NOT NULL, seen TEXT, PRIMARY KEY (repo, oid))")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "approvals", "kind", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "approvals", "ended", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "approvals", "ended_why", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "approvals", "held", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "lfs_objects", "seen", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    // By oid alone, as a GC pass and an upload look them up (mf-yxfb): the key starts with the
    // repo, so without this each such statement read the whole table, a write under the lock.
    retry_busy(|| c.execute_batch("CREATE INDEX IF NOT EXISTS lfs_objects_oid ON lfs_objects (oid)")).with_context(|| format!("setting up {}", path.display()))?;
    // The last LFS GC pass (mf-1l2.5): when it ran and what it removed, which `mf lfs status`
    // reports. One row, replaced by each pass: only the newest one is worth keeping, and a row
    // already present when a restored mf.db arrives must be replaced, not fail its insert.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS lfs_gc (id INTEGER PRIMARY KEY CHECK (id = 1), at TEXT NOT NULL, objects INTEGER NOT NULL, chunks INTEGER NOT NULL, claims INTEGER NOT NULL, grace_days INTEGER NOT NULL)")).with_context(|| format!("setting up {}", path.display()))?;
    // Whether the pass finished, why it did not, and whether it was a list-only pass (mf-757z).
    // Nullable or defaulted so an older mf after a rollback still inserts and reads its row.
    retry_busy(|| add_column(&c, "lfs_gc", "complete", "INTEGER NOT NULL DEFAULT 1")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "lfs_gc", "error", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "lfs_gc", "list_only", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    // What keeps a GC pass and the store's writers off each other's keys (mf-7ljf, lfs/guard.rs).
    // An older mf ignores both.
    retry_busy(|| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS lfs_written (seq INTEGER PRIMARY KEY AUTOINCREMENT, hash TEXT NOT NULL UNIQUE, at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS lfs_deleting (id INTEGER PRIMARY KEY AUTOINCREMENT, hash TEXT NOT NULL, key TEXT NOT NULL, pass TEXT NOT NULL, at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS lfs_deleting_hash ON lfs_deleting (hash);",
        )
    })
    .with_context(|| format!("setting up {}", path.display()))?;
    // Identities (mf-7b2.4): a principal (an actor: an agent's name or a person) as known to another
    // provider, e.g. ("dev1", "wicket", "spiffe://…/a/dev1"); and who last pushed each branch.
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS identities (actor TEXT NOT NULL, provider TEXT NOT NULL, subject TEXT NOT NULL, added TEXT NOT NULL, PRIMARY KEY (actor, provider))")).with_context(|| format!("setting up {}", path.display()))?;
    // Recorded at the actor's first OIDC sign-in, not registered by an owner. What an older mf wrote
    // can't be told apart and counts as registered, as it did there.
    retry_busy(|| add_column(&c, "identities", "first_use", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS branch_owner (repo TEXT NOT NULL, git_ref TEXT NOT NULL, actor TEXT NOT NULL, PRIMARY KEY (repo, git_ref))")).with_context(|| format!("setting up {}", path.display()))?;
    // The verified wicket caller of a branch's pusher, review requester and reviewer (mf-dlf.7).
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS branch_callers (repo TEXT NOT NULL, git_ref TEXT NOT NULL, role TEXT NOT NULL, principal TEXT NOT NULL, session TEXT, at TEXT NOT NULL, PRIMARY KEY (repo, git_ref, role))")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| c.execute_batch("CREATE TABLE IF NOT EXISTS schedule_fired (repo TEXT NOT NULL, workflow TEXT NOT NULL, minute TEXT NOT NULL, PRIMARY KEY (repo, workflow, minute))")).with_context(|| format!("setting up {}", path.display()))?;
    // Scoped tokens (mf-ufy.3): the branches it may push (JSON list of patterns), and no merging.
    retry_busy(|| add_column(&c, "tokens", "push", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "tokens", "no_merge", "INTEGER NOT NULL DEFAULT 0")).with_context(|| format!("setting up {}", path.display()))?;
    // Read scope (mf-hz1.1): repos a token may only read (JSON list; `*` for all).
    retry_busy(|| add_column(&c, "tokens", "read_repos", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    // The box's spawn name (mf-hg1.3): nullable for rows an older mf wrote, which can only be
    // adopted by their run id. `fetched` is 1 once its payload was claimed, 0 while it hasn't;
    // NULL (old row) means the old mf recorded it only to adopt it, so it is read as fetched.
    retry_busy(|| add_column(&c, "spawn_boxes", "name", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spawn_boxes", "fetched", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    // Where a box runs, and whether it is its job's one retry (mf-9sp4); NULL in an older mf's rows.
    retry_busy(|| add_column(&c, "spawn_boxes", "node", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spawn_boxes", "retry_of", "TEXT")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spawn_boxes", "end_exit", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    retry_busy(|| add_column(&c, "spawn_boxes", "end_feed", "INTEGER")).with_context(|| format!("setting up {}", path.display()))?;
    // When each token was last used, and its renewal asks (mf-hz1.6).
    retry_busy(|| crate::token_renewal::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    import_users_toml(&c, root)?;
    // Grants (mf-hz1.2): tokens' flags become grants, once.
    retry_busy(|| crate::grants::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    // The repositories kept for reading only (mf-lmtk).
    retry_busy(|| crate::archived_repo::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    crate::grants::migrate(&c).with_context(|| format!("migrating tokens to grants in {}", path.display()))?;
    // People (mf-spl.7.3): each token's person a people row, and the records' other names reserved.
    retry_busy(|| crate::people::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    crate::people::migrate(&c, root).with_context(|| format!("migrating people in {}", path.display()))?;
    crate::grants::type_principals(&c, root).with_context(|| format!("typing the grants' principals in {}", path.display()))?;
    retry_busy(|| crate::ci_evidence::setup(&c)).with_context(|| format!("setting up {}", path.display()))?;
    import_spool_files(&c, root)?;
    SET_UP.lock().unwrap().get_or_insert_with(Default::default).insert(path);
    Ok(c)
}

/// Run `f` again (up to ~10 s) while SQLite says the database is busy or locked: for steps
/// SQLite refuses at once rather than waiting out the busy timeout.
fn retry_busy<T>(mut f: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let t0 = std::time::Instant::now();
    loop {
        match f() {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) && t0.elapsed() < Duration::from_secs(10) =>
            {
                std::thread::sleep(Duration::from_millis(20 + u64::from(rand::random::<u8>() % 80)));
            }
            r => return r,
        }
    }
}

/// users.toml's tokens, imported once (recorded in `meta`). The file is left as it was, so a
/// rollback to a build that reads only users.toml still finds its tokens; this build never reads
/// it again, and a change made to it later does nothing.
fn import_users_toml(c: &Connection, root: &Path) -> Result<()> {
    const DONE: &str = "users_toml_imported";
    let p = root.join("users.toml");
    if !p.exists() {
        return Ok(());
    }
    let done = |c: &Connection| -> rusqlite::Result<bool> { c.query_row("SELECT count(*) FROM meta WHERE key = ?1", [DONE], |r| r.get::<_, i64>(0)).map(|n| n > 0) };
    if done(c)? {
        return Ok(());
    }
    // One process imports, even when two open a fresh database at once.
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> Result<usize> {
        if done(c)? {
            return Ok(0);
        }
        let s = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let users: crate::config::Users = toml::from_str(&s).with_context(|| format!("parsing {}", p.display()))?;
        for t in &users.tokens {
            insert(c, t)?;
        }
        c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![DONE, chrono::Utc::now().to_rfc3339()])?;
        Ok(users.tokens.len())
    })();
    match r {
        Ok(n) => {
            c.execute_batch("COMMIT")?;
            if n > 0 {
                eprintln!("mf: imported {n} token(s) from {} into {FILE}; mf no longer reads that file", p.display());
            }
            Ok(())
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn insert(c: &Connection, t: &TokenEntry) -> Result<()> {
    c.execute(
        "INSERT INTO tokens (sha256, user, role, agent, repos, expires, created, read_only, push, no_merge, read_repos) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            t.sha256,
            t.user,
            t.role.to_string(),
            t.agent,
            t.repos.as_ref().map(|r| serde_json::to_string(r).unwrap()),
            t.expires,
            t.created,
            t.read_only,
            t.push.as_ref().map(|r| serde_json::to_string(r).unwrap()),
            t.no_merge,
            t.read_repos.as_ref().map(|r| serde_json::to_string(r).unwrap())
        ],
    )?;
    Ok(())
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<TokenEntry> {
    let role: String = r.get(2)?;
    let repos: Option<String> = r.get(4)?;
    Ok(TokenEntry {
        sha256: r.get(0)?,
        user: r.get(1)?,
        role: Role::parse(&role).unwrap_or(Role::Agent),
        agent: r.get(3)?,
        repos: repos.and_then(|s| serde_json::from_str(&s).ok()),
        expires: r.get(5)?,
        created: r.get(6)?,
        read_only: r.get(7)?,
        push: r.get::<_, Option<String>>(8)?.and_then(|s| serde_json::from_str(&s).ok()),
        no_merge: r.get(9)?,
        read_repos: r.get::<_, Option<String>>(10)?.and_then(|s| serde_json::from_str(&s).ok()),
    })
}

const COLS: &str = "sha256, user, role, agent, repos, expires, created, read_only, push, no_merge, read_repos";

/// Every token, oldest first.
pub fn tokens(c: &Connection) -> Result<Vec<TokenEntry>> {
    let mut st = c.prepare(&format!("SELECT {COLS} FROM tokens ORDER BY created, rowid"))?;
    let v = st.query_map([], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// Inserts a token and records its flags as its principal's grants (mf-hz1.2). `raise` is for a
/// token an operator makes locally; a token minted over the API (`raise` false) only gives grants
/// to a principal mf has no grant or token for, so it never raises or revives anyone's.
pub fn add(c: &Connection, t: &TokenEntry, raise: bool) -> Result<()> {
    // A token is a person's (mf-spl.7.3): its person is a people row (made here for a new one,
    // never from a tombstone), and an agent's name is never a person's.
    if let Some(a) = &t.agent
        && let Some(why) = crate::people::reserved_for_agent(c, a)?
    {
        bail!("the agent name {a:?} is taken: {why}");
    }
    // One write transaction, taken at once (IMMEDIATE, so racing mints wait instead of failing
    // to upgrade a read lock): the person, the token, its grants and an admin role land together.
    retry_busy(|| c.execute_batch("BEGIN IMMEDIATE"))?;
    let r = add_in(c, t, raise);
    match r {
        Ok(()) => retry_busy(|| c.execute_batch("COMMIT")).map_err(Into::into),
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn add_in(c: &Connection, t: &TokenEntry, raise: bool) -> Result<()> {
    if raise {
        crate::people::add(c, &t.user, "token")?;
    } else if !crate::people::get(c, &t.user)?.is_some_and(|p| p.state == "active" && p.handle == t.user) {
        // A token minted over the API never makes a person (fail closed, as the design does for
        // an unknown person): only an operator on the server's machine does.
        bail!("{} is not one of mf's people (an operator adds them: mf token add --root --new-person)", t.user);
    }
    if raise {
        insert(c, t)?;
        crate::grants::for_token(c, t)?;
        // A person's own unrestricted owner token, made on the server's machine, makes them the
        // forge's admin, as the migration makes today's owners (after its grants: they decide).
        crate::people::admin_from_token(c, t)?;
    } else {
        let fresh = crate::grants::is_new_principal(c, &crate::grants::key(t.agent.as_deref(), &t.user))?;
        insert(c, t)?;
        if fresh {
            crate::grants::for_token(c, t)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn insert_for_test(c: &Connection, t: &TokenEntry) {
    insert(c, t).unwrap();
}

/// Record that the token `minter` (a hash) minted `token` (a hash).
pub fn record_minter(c: &Connection, token: &str, minter: &str) -> Result<()> {
    c.execute("INSERT OR REPLACE INTO token_minters (token, minter) VALUES (?1, ?2)", params![token, minter])?;
    Ok(())
}

/// The hash of the token that minted `token` (a hash), if it was minted over the API.
pub fn minter_of(c: &Connection, token: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT minter FROM token_minters WHERE token = ?1", [token], |r| r.get(0)).optional()?)
}

/// Remove the one token whose hash starts with `prefix`, in one transaction.
pub fn revoke(c: &mut Connection, prefix: &str) -> Result<TokenEntry> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let hits = {
        let mut st = tx.prepare(&format!("SELECT {COLS} FROM tokens WHERE substr(sha256, 1, ?2) = ?1"))?;
        st.query_map(params![prefix, prefix.len() as i64], row)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let gone = match &hits[..] {
        [t] => t.clone(),
        [] => bail!("no token {prefix}"),
        _ => bail!("{prefix} matches {} tokens: give more digits", hits.len()),
    };
    tx.execute("DELETE FROM tokens WHERE sha256 = ?1", [&gone.sha256])?;
    tx.execute("DELETE FROM token_use WHERE sha256 = ?1", [&gone.sha256])?;
    tx.execute("DELETE FROM token_renewals WHERE sha256 = ?1", [&gone.sha256])?;
    tx.commit()?;
    Ok(gone)
}

/// A transaction that will write, holding the write lock from its start (mf-xhe0). A deferred one
/// that reads first is refused at once, whatever the busy timeout, when another connection wrote
/// between its read and its write. Not while this thread holds one on another connection.
pub fn write_tx(c: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
}

/// A consistent copy of the database at `out` (for backup.sh), while the server runs.
pub fn snapshot(root: &Path, out: &Path) -> Result<()> {
    if out.exists() {
        bail!("{} exists", out.display());
    }
    let c = open(root)?;
    c.execute("VACUUM INTO ?1", [out.to_string_lossy()])?;
    Ok(())
}

/// Whether (repo, branch, head) has already been told its CI result (mf-wbi.3).
pub fn ci_finished_told(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<bool> {
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM ci_finished_seen WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3",
        rusqlite::params![repo, git_ref, sha],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Mark (repo, branch, head) told its CI result, only after its message is queued for send (mf-wbi.3).
pub fn mark_ci_finished_seen(c: &Connection, repo: &str, git_ref: &str, sha: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO ci_finished_seen (repo, git_ref, sha, at) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![repo, git_ref, sha, now],
    )?;
    c.execute("DELETE FROM ci_finished_seen WHERE at < ?1", [now - 30 * 86400])?;
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::config::{NewToken, Root};

    #[test]
    fn a_jobs_usual_time_is_the_median_of_its_newest_twenty_passes_in_our_own_boxes() {
        // mf-pg06.8: "usually N min". GitHub's passes are kept apart and not said.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        for (i, s) in [600, 700].into_iter().enumerate() {
            job_time_add(&c, "r", "ci/test", false, s, i as i64).unwrap();
        }
        job_time_add(&c, "r", "ci/test", true, 9000, 2).unwrap();
        assert!(job_times_usual(&c, "r").unwrap().is_empty(), "two passes are no usual time");
        job_time_add(&c, "r", "ci/test", false, 800, 3).unwrap();
        assert_eq!(job_times_usual(&c, "r").unwrap().get("ci/test"), Some(&700));
        assert!(job_times_usual(&c, "other").unwrap().is_empty());
        for i in 0..20 {
            job_time_add(&c, "r", "ci/test", false, 100, 10 + i).unwrap();
        }
        assert_eq!(job_times_usual(&c, "r").unwrap().get("ci/test"), Some(&100), "the older ones are gone");
        let kept: i64 = c.query_row("SELECT count(*) FROM job_times WHERE github = 0", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 20);
    }

    #[test]
    fn a_merger_mark_is_only_the_newest_pushs_head() {
        // mf-14i7: a mark outlives no later push, merging or not, and no deletion.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let r = "refs/heads/agent/b";
        set_merger_head(&c, "r", r, "x").unwrap();
        assert!(merger_head(&c, "r", r, "x").unwrap());
        assert!(!merger_head(&c, "r", "refs/heads/agent/other", "x").unwrap(), "a mark is its branch's");
        set_merger_head(&c, "r", r, "y").unwrap();
        assert!(!merger_head(&c, "r", r, "x").unwrap() && merger_head(&c, "r", r, "y").unwrap());
        // A push by a token that may not merge (or a deletion) clears the marks.
        clear_merger_heads(&c, "r", r).unwrap();
        assert!(!merger_head(&c, "r", r, "y").unwrap() && !merger_head(&c, "r", r, "x").unwrap());
    }

    #[test]
    fn a_jobs_reserve_is_its_recent_mean_with_a_margin_once_it_has_three() {
        // mf-a0a: wicket's tests job peaked 4.1-5.3 GB while reserving 7.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        assert_eq!(job_memory_reserve(&c, "w", "tests/tests").unwrap(), None);
        for (i, mb) in [3000u64, 3400, 3200].iter().enumerate() {
            job_memory_add(&c, "w", "tests/tests", *mb, i as i64).unwrap();
        }
        // mean 3200, a quarter more 4000, up to 256s: 4096.
        assert_eq!(job_memory_reserve(&c, "w", "tests/tests").unwrap(), Some(4096));
        assert_eq!(job_memory_reserve(&c, "w", "ci/checks").unwrap(), None, "per job");
        for i in 0..3 {
            job_memory_add(&c, "w", "tiny", 10, i).unwrap();
        }
        assert_eq!(job_memory_reserve(&c, "w", "tiny").unwrap(), Some(1024), "at least 1 GiB: mf's zone's reserve, below which wicket refuses a child");
        for i in 3..30 {
            job_memory_add(&c, "w", "tests/tests", 3200, i).unwrap();
        }
        assert_eq!(c.query_row("SELECT COUNT(*) FROM job_memory WHERE job = 'tests/tests'", [], |r| r.get::<_, i64>(0)).unwrap(), 20, "the newest 20 kept");
    }

    #[test]
    fn a_commit_moved_first_is_claimed_next_then_the_rest_oldest_first() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |repo: &str, sha: &str| Job { repo: repo.into(), git_ref: format!("refs/heads/agent/{sha}"), sha: sha.into(), pushed_by: "x".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        for (r, s) in [("wicket", "a1"), ("wicket", "a2"), ("microforge", "b1"), ("wicket", "a3")] {
            spool_add(&c, &job(r, s)).unwrap();
        }
        assert_eq!(spool_first(&c, "microforge", "b1", 1).unwrap(), 1);
        assert_eq!(spool_first(&c, "wicket", "a3", 2).unwrap(), 1);
        assert_eq!(spool_first(&c, "wicket", "nope", 3).unwrap(), 0);
        let order: Vec<String> = spool_waiting(&c).unwrap().into_iter().map(|j| j.sha).collect();
        assert_eq!(order, ["a3", "b1", "a1", "a2"], "the newest moved first, then the rest oldest first");
        let (_, next) = spool_claim(&c, "me", i64::MAX).unwrap().unwrap();
        assert_eq!(next.sha, "a3");
        // A database from before the column gets it on open.
        let old = tempfile::tempdir().unwrap();
        let oc = Connection::open(old.path().join(FILE)).unwrap();
        oc.execute_batch("CREATE TABLE spool (id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, pushed_by TEXT NOT NULL, on_behalf_of TEXT, added TEXT NOT NULL, claimed_by TEXT)").unwrap();
        drop(oc);
        let c = open(old.path()).unwrap();
        spool_add(&c, &job("wicket", "z")).unwrap();
        assert_eq!(spool_first(&c, "wicket", "z", 1).unwrap(), 1);
    }

    #[test]
    fn a_drain_lets_only_its_named_commits_out_of_the_spool() {
        // mf-ivaz: while draining, a worker takes only the runs the drain lets through.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |sha: &str| Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        spool_add(&c, &job("first")).unwrap();
        spool_add(&c, &job("deploy")).unwrap();
        let only = [("r".to_string(), "deploy".to_string())];
        assert_eq!(spool_claim_of(&c, "w", i64::MAX, Some(&only)).unwrap().map(|(_, j)| j.sha), Some("deploy".into()), "the named one, though another is ahead of it");
        assert!(spool_claim_of(&c, "w", i64::MAX, Some(&only)).unwrap().is_none(), "nothing else");
        assert!(spool_claim_of(&c, "w", i64::MAX, Some(&[])).unwrap().is_none(), "none named: none taken");
        assert_eq!(spool_claim(&c, "w", i64::MAX).unwrap().map(|(_, j)| j.sha), Some("first".into()));
    }

    #[test]
    fn a_spooled_commit_knows_its_place_in_line_before_its_run_has_a_number() {
        // mf-4xpc: a head pushed during a drain waits in the spool, unnumbered; mf ci status showed
        // "no CI result yet". Its place is in the order workers take rows: main's before branches.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |git_ref: &str, sha: &str| Job { repo: "r".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        spool_add(&c, &job("refs/heads/agent/a", "a1")).unwrap();
        spool_add(&c, &job("refs/heads/agent/b", "b1")).unwrap();
        spool_add(&c, &job("refs/heads/main", "m1")).unwrap();
        let at = |sha: &str| spool_place(&c, "r", sha).unwrap().map(|p| (p.claimed, p.place, p.of));
        assert_eq!((at("m1"), at("a1"), at("b1")), (Some((false, 1, 3)), Some((false, 2, 3)), Some((false, 3, 3))));
        assert_eq!(at("gone"), None, "a commit the spool doesn't hold has no place");
        let (id, _) = spool_claim(&c, "w1", i64::MAX).unwrap().unwrap();
        assert_eq!(at("m1"), Some((true, 0, 2)), "taken by a worker: no place in line");
        assert_eq!(at("a1"), Some((false, 1, 2)), "the rest move up");
        spool_done(&c, id).unwrap();
        assert_eq!(at("m1"), None);
    }

    #[test]
    fn main_and_merge_queue_runs_leave_the_spool_before_branch_runs() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |git_ref: &str, sha: &str, by: &str| Job { repo: "wicket".into(), git_ref: git_ref.into(), sha: sha.into(), pushed_by: by.into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        spool_add(&c, &job("refs/heads/agent/a", "branch1", "alex")).unwrap();
        spool_add(&c, &job("refs/mf/queue/7", "queue1", "mf-queue")).unwrap();
        spool_add(&c, &job("refs/heads/agent/b", "branch2", "alex")).unwrap();
        spool_add(&c, &job("refs/heads/main", "main1", "alex")).unwrap();
        spool_add(&c, &job("refs/heads/agent/c", "moved", "alex")).unwrap();
        assert_eq!(spool_first(&c, "wicket", "moved", 1).unwrap(), 1);
        let order: Vec<String> = spool_waiting(&c).unwrap().into_iter().map(|j| j.sha).collect();
        assert_eq!(order, ["moved", "queue1", "main1", "branch1", "branch2"], "moved first, then main and the queue, then branches, each oldest first");
        let (_, next) = spool_claim(&c, "me", i64::MAX).unwrap().unwrap();
        assert_eq!(next.sha, "moved");
        let (_, next) = spool_claim(&c, "me", i64::MAX).unwrap().unwrap();
        assert_eq!(next.sha, "queue1", "a merge-queue run before the older branch run");
    }

    #[test]
    fn users_toml_is_imported_once_and_set_aside() {
        let d = tempfile::tempdir().unwrap();
        let h = crate::config::hash_token("mf_old");
        std::fs::write(d.path().join("users.toml"), format!("[[token]]\nuser = \"alex\"\nrole = \"owner\"\nsha256 = \"{h}\"\ncreated = \"2026-11-01T00:00:00Z\"\n")).unwrap();
        let root = Root::new(d.path());
        let u = root.users().unwrap();
        assert_eq!(u.tokens.len(), 1);
        assert!(u.lookup("mf_old").is_some(), "the imported token works");
        // Left in place (a rollback's build reads it), and never imported again.
        assert!(d.path().join("users.toml").exists());
        let t = root.add_token("alex", Role::Agent, &NewToken::default()).unwrap();
        root.revoke_token(&crate::config::hash_token(&t)[..12]).unwrap();
        root.revoke_token(&h[..12]).unwrap();
        assert!(root.users().unwrap().tokens.is_empty(), "the file's token, revoked, stays revoked");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.path().join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// A shell revoke racing API mints (separate connections, as two processes): every
    /// revoked token stays revoked, and every mint is kept (the bug mf-chb.1 names).
    #[test]
    fn mints_racing_revokes_lose_nothing() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        let doomed: Vec<String> = (0..10).map(|_| root.add_token("alex", Role::Agent, &NewToken::default()).unwrap()).collect();
        let ids: Vec<String> = doomed.iter().map(|t| crate::config::hash_token(t)[..12].to_string()).collect();
        let minted = std::sync::Mutex::new(vec![]);
        std::thread::scope(|s| {
            s.spawn(|| {
                for id in &ids {
                    Root::new(d.path()).revoke_token(id).unwrap();
                }
            });
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..10 {
                        let t = Root::new(d.path()).add_token("alex", Role::Agent, &NewToken::default()).unwrap();
                        minted.lock().unwrap().push(t);
                    }
                });
            }
        });
        let u = root.users().unwrap();
        for t in &doomed {
            assert!(u.lookup(t).is_none(), "a revoked token came back");
        }
        for t in minted.lock().unwrap().iter() {
            assert!(u.lookup(t).is_some(), "a minted token was lost");
        }
        assert_eq!(u.tokens.len(), 40);
    }

    fn job(sha: &str) -> crate::hooks::Job {
        crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: sha.into(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }
    }

    /// Workers racing on the spool from separate connections (as separate processes would): every
    /// job is taken exactly once, and no run number is handed out twice (mf-chb.1).
    #[test]
    fn racing_workers_take_each_job_once_and_numbers_never_repeat() {
        let d = tempfile::tempdir().unwrap();
        {
            let c = open(d.path()).unwrap();
            for i in 0..60 {
                spool_add(&c, &job(&format!("{i:040}"))).unwrap();
            }
        }
        let taken = std::sync::Mutex::new(vec![]);
        let numbers = std::sync::Mutex::new(vec![]);
        std::thread::scope(|s| {
            for w in 0..6 {
                let (taken, numbers, root) = (&taken, &numbers, d.path());
                s.spawn(move || {
                    let c = open(root).unwrap();
                    while let Some((id, j)) = spool_claim(&c, &format!("w{w}"), i64::MAX).unwrap() {
                        numbers.lock().unwrap().push(next_run(&c).unwrap());
                        taken.lock().unwrap().push(j.sha);
                        spool_done(&c, id).unwrap();
                    }
                });
            }
        });
        let mut t = taken.into_inner().unwrap();
        t.sort();
        t.dedup();
        assert_eq!(t.len(), 60, "every job once");
        let mut n = numbers.into_inner().unwrap();
        n.sort();
        assert_eq!(n, (1..=60).collect::<Vec<u64>>(), "run numbers 1..60, none twice");
    }

    #[test]
    fn a_runner_takes_gating_jobs_before_ones_that_dont_gate() {
        // Wicket, 2026-12-04: a commit's smoke gate isn't stuck behind a nightly or advisory job.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |name: &str| RemoteJob {
            id: 0, profile: "host".into(), repo: "r".into(), sha: "s".into(), git_ref: "refs/heads/main".into(), job: name.into(), run: 1,
            script: "true".into(), env: "{}".into(), timeout_s: 60, log: "/dev/null".into(), state: "queued".into(), claimed_by: None, claimed_at: None,
            beat: None, exit_code: None, timed_out: None, why: None, created: 1,
        };
        let nightly = remote_add(&c, &job("e2e-nightly/suite")).unwrap();
        remote_set_low(&c, nightly).unwrap();
        let smoke = remote_add(&c, &job("e2e/smoke")).unwrap();
        let later = remote_add(&c, &job("e2e/smoke2")).unwrap();
        // Each started before the next claim: else the next claim is the same one again (mf-g9fu).
        let take = |c: &Connection| {
            let id = remote_claim(c, "host", "r", None, 10).unwrap().unwrap().id;
            assert!(remote_beat(c, id, "r", None, 11).unwrap());
            id
        };
        assert_eq!(take(&c), smoke, "the gating one, though queued later");
        assert_eq!(take(&c), later, "oldest first among gating ones");
        assert_eq!(take(&c), nightly);
    }

    #[test]
    fn a_schedule_fires_once_a_minute() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        assert!(schedule_fire(&c, "w", "e2e-nightly", "2026-12-05T03:45Z").unwrap());
        assert!(!schedule_fire(&c, "w", "e2e-nightly", "2026-12-05T03:45Z").unwrap(), "once");
        assert!(schedule_fire(&c, "w", "e2e-nightly", "2026-12-06T03:45Z").unwrap(), "the next night");
        assert!(schedule_fire(&c, "w", "other", "2026-12-05T03:45Z").unwrap(), "each workflow its own");
    }

    #[test]
    fn a_runs_typical_waiting_and_running_are_medians_kept_apart() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        run_time_add(&c, "r", RUN_BRANCH, 10, 100, 1).unwrap();
        run_time_add(&c, "r", RUN_BRANCH, 900, 300, 2).unwrap();
        assert!(run_time_typical(&c).unwrap().is_empty(), "two runs aren't enough to say");
        run_time_add(&c, "r", RUN_BRANCH, 30, 200, 3).unwrap();
        run_time_add(&c, "r", RUN_MAIN, 5, 900, 4).unwrap();
        let t = run_time_typical(&c).unwrap();
        assert_eq!(t.get(&("r".to_string(), RUN_BRANCH)), Some(&(30, 200)), "each the median of its own, never summed");
        assert_eq!(t.get(&("r".to_string(), RUN_MAIN)), None, "main's runs are counted apart");
        for i in 0..3 {
            run_time_add(&c, "r", RUN_QUEUE, 20, 2000, 5 + i).unwrap();
        }
        assert_eq!(run_time_typical(&c).unwrap().get(&("r".to_string(), RUN_QUEUE)), Some(&(20, 2000)), "and so are the merge queue's");
        assert_eq!(run_time_typical(&c).unwrap().get(&("r".to_string(), RUN_BRANCH)), Some(&(30, 200)));
        // Only the newest 20 count, and only 50 are kept.
        for i in 0..60 {
            run_time_add(&c, "r", RUN_BRANCH, 60, 1000, 10 + i).unwrap();
        }
        assert_eq!(run_time_typical(&c).unwrap().get(&("r".to_string(), RUN_BRANCH)), Some(&(60, 1000)));
        let kept: i64 = c.query_row("SELECT COUNT(*) FROM run_times WHERE repo = 'r' AND main = 0", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 50);
    }

    #[test]
    fn a_runner_job_is_claimed_once_and_only_its_runner_reports_it() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = |profile: &str| RemoteJob {
            id: 0, profile: profile.into(), repo: "r".into(), sha: "s".into(), git_ref: "refs/heads/main".into(), job: "e2e/suite".into(), run: 1,
            script: "true".into(), env: "{}".into(), timeout_s: 60, log: "/dev/null".into(), state: "queued".into(), claimed_by: None, claimed_at: None,
            beat: None, exit_code: None, timed_out: None, why: None, created: 1,
        };
        let a = remote_add(&c, &job("host")).unwrap();
        let b = remote_add(&c, &job("host")).unwrap();
        remote_add(&c, &job("other")).unwrap();
        assert_eq!(remote_claim(&c, "host", "r1", None, 10).unwrap().unwrap().id, a, "oldest first");
        assert_eq!(remote_claim(&c, "host", "r2", None, 10).unwrap().unwrap().id, b);
        assert!(remote_claim(&c, "host", "r3", None, 10).unwrap().is_none(), "the other profile's job isn't host's");
        assert!(remote_beat(&c, a, "r1", None, 20).unwrap());
        assert!(!remote_beat(&c, a, "r2", None, 20).unwrap(), "not r2's job");
        assert!(!remote_finish(&c, a, "r2", 0, false).unwrap());
        assert!(remote_finish(&c, a, "r1", 3, false).unwrap());
        assert!(!remote_finish(&c, a, "r1", 0, false).unwrap(), "once done, done");
        let got = remote_get(&c, a).unwrap().unwrap();
        assert_eq!((got.state.as_str(), got.exit_code, got.timed_out), ("done", Some(3), Some(false)));
        // mf ending a job itself: the runner's late result is refused.
        remote_end(&c, b, "its runner stopped answering").unwrap();
        assert!(!remote_finish(&c, b, "r2", 0, false).unwrap());
        assert_eq!(remote_get(&c, b).unwrap().unwrap().why.as_deref(), Some("its runner stopped answering"));
    }

    #[test]
    fn a_claim_whose_answer_was_lost_gets_the_same_job_and_a_started_one_is_never_handed_out_again() {
        // mf-g9fu: a claim marks the job claimed before its answer goes out; the answer lost, the
        // runner claims again and must get that job, never a second copy of it anywhere.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let job = || RemoteJob {
            id: 0, profile: "deploy".into(), repo: "r".into(), sha: "s".into(), git_ref: "refs/heads/main".into(), job: "build/deploy".into(), run: 1,
            script: "true".into(), env: "{}".into(), timeout_s: 60, log: "/dev/null".into(), state: "queued".into(), claimed_by: None, claimed_at: None,
            beat: None, exit_code: None, timed_out: None, why: None, created: 1,
        };
        let a = remote_add(&c, &job()).unwrap();
        let b = remote_add(&c, &job()).unwrap();
        // A runner sending a claim id: its first answer dropped, the repeat gets the same job.
        assert_eq!(remote_claim(&c, "deploy", "runner.deploy", Some("k1"), 10).unwrap().unwrap().id, a);
        let again = remote_claim(&c, "deploy", "runner.deploy", Some("k1"), 15).unwrap().unwrap();
        assert_eq!((again.id, again.state.as_str()), (a, "claimed"), "the same job, not b");
        // Another runner (another token) never gets it: it gets b.
        assert_eq!(remote_claim(&c, "deploy", "runner.other", Some("o1"), 16).unwrap().unwrap().id, b);
        assert!(remote_claim(&c, "deploy", "runner.third", None, 16).unwrap().is_none(), "a held job isn't anyone else's");
        // A new claim of the same runner while a never started (it restarted, say): rebound to it.
        assert_eq!(remote_claim(&c, "deploy", "runner.deploy", Some("k2"), 20).unwrap().unwrap().id, a);
        assert!(!remote_beat(&c, a, "runner.deploy", Some("k1"), 21).unwrap(), "the old claim's copy may not start it");
        assert!(!remote_claim_is(&c, a, Some("k1")).unwrap());
        assert_eq!(remote_started(&c, a).unwrap(), None);
        assert!(remote_beat(&c, a, "runner.deploy", Some("k2"), 22).unwrap(), "the new claim's starts it");
        assert_eq!(remote_started(&c, a).unwrap(), Some(22));
        // Started: no claim of anyone gets it again, whatever its id.
        assert!(remote_claim(&c, "deploy", "runner.deploy", Some("k3"), 30).unwrap().is_none());
        assert!(remote_claim(&c, "deploy", "runner.deploy", None, 30).unwrap().is_none());
        assert!(remote_claim(&c, "deploy", "runner.deploy", Some("k2"), 31).unwrap().is_none(), "not even a repeat of its own claim");
        assert!(remote_finish(&c, a, "runner.deploy", 0, false).unwrap());

        // A runner older than mf-g9fu, which sends no claim id: its answer lost, its next claim
        // gets the job back; once it beat or logged, never again.
        let o = remote_add(&c, &job()).unwrap();
        assert_eq!(remote_claim(&c, "deploy", "runner.old", None, 40).unwrap().unwrap().id, o);
        // mf's wait looked at the claim (quiet since 40) just before it was handed back: it may
        // not end the job under the runner that now has it.
        let seen = remote_get(&c, o).unwrap().unwrap();
        let back = remote_claim(&c, "deploy", "runner.old", None, 50).unwrap().unwrap();
        assert_eq!((back.id, back.claimed_at, back.beat), (o, Some(50), Some(50)), "handed back, with a fresh window to beat in");
        assert!(!remote_end_if(&c, o, "its runner stopped answering", seen.claimed_at, Some(seen.beat)).unwrap(), "the race: not ended");
        assert!(!remote_end_if(&c, o, "ran past its time", seen.claimed_at, None).unwrap());
        assert_eq!(remote_get(&c, o).unwrap().unwrap().state, "claimed");
        assert!(remote_beat(&c, o, "runner.old", None, 51).unwrap(), "no claim id: as before");
        let next = remote_add(&c, &job()).unwrap();
        assert_eq!(remote_claim(&c, "deploy", "runner.old", None, 60).unwrap().unwrap().id, next, "o started: the next job, not o");
    }

    #[test]
    fn a_job_mf_ended_is_never_handed_back() {
        // mf-g9fu: once mf's wait ended a quiet claim, the runner's next claim gets nothing.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let j = RemoteJob {
            id: 0, profile: "deploy".into(), repo: "r".into(), sha: "s".into(), git_ref: "refs/heads/main".into(), job: "build/deploy".into(), run: 1,
            script: "true".into(), env: "{}".into(), timeout_s: 60, log: "/dev/null".into(), state: "queued".into(), claimed_by: None, claimed_at: None,
            beat: None, exit_code: None, timed_out: None, why: None, created: 1,
        };
        let id = remote_add(&c, &j).unwrap();
        let seen = remote_claim(&c, "deploy", "runner.old", None, 10).unwrap().unwrap();
        assert!(remote_end_if(&c, id, "its runner stopped answering", seen.claimed_at, Some(seen.beat)).unwrap());
        assert!(remote_claim(&c, "deploy", "runner.old", None, 200).unwrap().is_none());
        assert!(remote_claim(&c, "deploy", "runner.old", Some("k"), 200).unwrap().is_none());
        assert!(!remote_beat(&c, id, "runner.old", None, 201).unwrap());
    }

    #[test]
    fn an_mf_db_from_before_claim_ids_opens_with_its_queued_jobs_and_the_old_build_still_works_on_the_new_one() {
        // mf-g9fu: the new columns are added to an old mf.db, which keeps its jobs; and the
        // statements of the build before (a failed deploy rolls back to it) work on the new table.
        let d = tempfile::tempdir().unwrap();
        {
            let old = Connection::open(d.path().join(FILE)).unwrap();
            old.execute_batch(
                "CREATE TABLE remote_jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, profile TEXT NOT NULL, repo TEXT NOT NULL, sha TEXT NOT NULL, git_ref TEXT NOT NULL,
                   job TEXT NOT NULL, run INTEGER NOT NULL, script TEXT NOT NULL, env TEXT NOT NULL, timeout_s INTEGER NOT NULL, log TEXT NOT NULL, state TEXT NOT NULL,
                   claimed_by TEXT, claimed_at INTEGER, beat INTEGER, exit_code INTEGER, timed_out INTEGER, why TEXT, created INTEGER NOT NULL, low INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created)
                   VALUES ('deploy', 'r', 's', 'refs/heads/main', 'build/deploy', 1, 'true', '{}', 60, '/dev/null', 'queued', 1);
                 INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created, claimed_by, claimed_at, beat)
                   VALUES ('deploy', 'r', 's0', 'refs/heads/main', 'build/deploy', 0, 'true', '{}', 60, '/dev/null', 'claimed', 0, 'runner.deploy', 5, 5);",
            )
            .unwrap();
        }
        let c = open(d.path()).unwrap();
        // The deploy job of the deploy bringing the new build in: claimed by the old build, its
        // runner (cloned, maybe restarted) is on it. Never handed out again; its beats and result
        // are taken as before.
        let deploying: i64 = c.query_row("SELECT id FROM remote_jobs WHERE sha = 's0'", [], |r| r.get(0)).unwrap();
        assert!(remote_started(&c, deploying).unwrap().is_some(), "a job claimed before the column counts as started");
        let got = remote_claim(&c, "deploy", "runner.deploy", Some("k"), 10).unwrap().expect("its queued job survives");
        assert_ne!(got.id, deploying, "the running deploy job isn't handed back to its restarted runner");
        assert!(remote_beat(&c, deploying, "runner.deploy", None, 10).unwrap(), "an old runner's beat on it is taken");
        assert!(remote_finish(&c, deploying, "runner.deploy", 0, false).unwrap(), "and its result");
        assert!(remote_beat(&c, got.id, "runner.deploy", Some("k"), 11).unwrap());
        // The old build's claim, beat and finish, as it wrote them, on the new table.
        c.execute("INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created) VALUES ('deploy', 'r', 's2', 'refs/heads/main', 'build/deploy', 2, 'true', '{}', 60, '/dev/null', 'queued', 2)", []).unwrap();
        let id: i64 = c.query_row("SELECT id FROM remote_jobs WHERE profile = 'deploy' AND state = 'queued' ORDER BY low, id LIMIT 1", [], |r| r.get(0)).unwrap();
        assert_eq!(c.execute("UPDATE remote_jobs SET state = 'claimed', claimed_by = 'old', claimed_at = 20, beat = 20 WHERE id = ?1", [id]).unwrap(), 1);
        assert_eq!(c.execute("UPDATE remote_jobs SET beat = 21 WHERE id = ?1 AND claimed_by = 'old' AND state = 'claimed'", [id]).unwrap(), 1);
        assert_eq!(c.execute("UPDATE remote_jobs SET state = 'done', exit_code = 0, timed_out = 0 WHERE id = ?1 AND claimed_by = 'old' AND state = 'claimed'", [id]).unwrap(), 1);
        let mut st = c.prepare(&format!("SELECT {REMOTE_COLS} FROM remote_jobs WHERE id = ?1")).unwrap();
        assert_eq!(st.query_row([id], remote_row).unwrap().exit_code, Some(0));
    }

    #[test]
    fn a_job_the_build_before_claimed_and_saw_beat_is_never_handed_back_after_a_rollback_and_back() {
        // mf-g9fu: rolled back, the old build claims and takes beats with its own SQL (no claim id,
        // no `started`); deployed again, the new build must not hand that job to its runner again.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        for sha in ["beaten", "quiet"] {
            c.execute("INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created) VALUES ('deploy', 'r', ?1, 'refs/heads/main', 'build/deploy', 1, 'true', '{}', 60, '/dev/null', 'queued', 1)", [sha]).unwrap();
        }
        // The old build: claim (as it wrote it) and one beat on the first.
        let id_of = |c: &Connection, sha: &str| -> i64 { c.query_row("SELECT id FROM remote_jobs WHERE sha = ?1", [sha], |r| r.get(0)).unwrap() };
        let id = |sha: &str| id_of(&c, sha);
        c.execute("UPDATE remote_jobs SET state = 'claimed', claimed_by = 'runner.deploy', claimed_at = 20, beat = 20 WHERE id = ?1", [id("beaten")]).unwrap();
        assert_eq!(c.execute("UPDATE remote_jobs SET beat = 21 WHERE id = ?1 AND claimed_by = 'runner.deploy' AND state = 'claimed'", [id("beaten")]).unwrap(), 1);
        drop(c);
        let c = open(d.path()).unwrap();
        let id = |sha: &str| id_of(&c, sha);
        let got = remote_claim(&c, "deploy", "runner.deploy", None, 30).unwrap().expect("the queued one");
        assert_eq!(got.id, id("quiet"), "not the job the old build saw beat");
        assert!(remote_finish(&c, id("beaten"), "runner.deploy", 0, false).unwrap(), "its result is still taken");
    }

    #[test]
    fn an_open_stopped_between_adding_started_and_marking_old_claims_marks_them_on_the_next_open() {
        // mf-g9fu: the column and the marking of the jobs claimed before it are one transaction, so
        // an open that stops between them (here a trigger aborts the marking) leaves no column, and
        // the next open marks them.
        let d = tempfile::tempdir().unwrap();
        {
            let old = Connection::open(d.path().join(FILE)).unwrap();
            old.execute_batch(
                "CREATE TABLE remote_jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, profile TEXT NOT NULL, repo TEXT NOT NULL, sha TEXT NOT NULL, git_ref TEXT NOT NULL,
                   job TEXT NOT NULL, run INTEGER NOT NULL, script TEXT NOT NULL, env TEXT NOT NULL, timeout_s INTEGER NOT NULL, log TEXT NOT NULL, state TEXT NOT NULL,
                   claimed_by TEXT, claimed_at INTEGER, beat INTEGER, exit_code INTEGER, timed_out INTEGER, why TEXT, created INTEGER NOT NULL, low INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created, claimed_by, claimed_at, beat)
                   VALUES ('deploy', 'r', 's0', 'refs/heads/main', 'build/deploy', 0, 'true', '{}', 60, '/dev/null', 'claimed', 0, 'runner.deploy', 5, 5);
                 CREATE TRIGGER stop_marking BEFORE UPDATE ON remote_jobs BEGIN SELECT RAISE(ABORT, 'stopped'); END;",
            )
            .unwrap();
        }
        assert!(open(d.path()).is_err(), "the marking was stopped");
        Connection::open(d.path().join(FILE)).unwrap().execute_batch("DROP TRIGGER stop_marking").unwrap();
        let c = open(d.path()).unwrap();
        let id: i64 = c.query_row("SELECT id FROM remote_jobs WHERE sha = 's0'", [], |r| r.get(0)).unwrap();
        assert!(remote_started(&c, id).unwrap().is_some(), "a job claimed before the column counts as started");
        assert!(remote_claim(&c, "deploy", "runner.deploy", Some("k"), 10).unwrap().is_none(), "and isn't handed back");
    }

    #[test]
    fn a_job_the_build_before_claimed_takes_its_new_runners_claim_id() {
        // mf-g9fu: a job claimed under the build before has no claim id; mf updated (forward again
        // after a rollback), the runner on it, now new, beats and ends it with its claim's id.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        c.execute("INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created) VALUES ('deploy', 'r', 's', 'refs/heads/main', 'build/deploy', 1, 'true', '{}', 60, '/dev/null', 'queued', 1)", []).unwrap();
        let id: i64 = c.query_row("SELECT id FROM remote_jobs WHERE sha = 's'", [], |r| r.get(0)).unwrap();
        // The old build's claim, as it wrote it.
        assert_eq!(c.execute("UPDATE remote_jobs SET state = 'claimed', claimed_by = 'runner.deploy', claimed_at = 20, beat = 20 WHERE id = ?1", [id]).unwrap(), 1);
        assert!(!remote_beat(&c, id, "runner.other", Some("k"), 21).unwrap(), "not another runner's");
        assert!(remote_claim_is(&c, id, Some("k")).unwrap(), "its own runner's id holds it");
        assert!(remote_beat(&c, id, "runner.deploy", Some("k"), 21).unwrap(), "its runner's beat is taken");
        assert!(!remote_beat(&c, id, "runner.deploy", Some("k2"), 22).unwrap(), "and binds it: another claim's isn't");
        assert!(!remote_claim_is(&c, id, Some("k2")).unwrap());
        assert!(remote_claim_is(&c, id, Some("k")).unwrap());
        assert!(remote_finish(&c, id, "runner.deploy", 0, false).unwrap(), "its result is taken");
    }

    #[test]
    fn flaky_tests_are_counted_per_test_over_time() {
        // mf-wqy.1: a test that passes only on retry is counted per repo and test, keeping its
        // last file/line and total retries across runs and reopens.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        assert_eq!(flaky_test_record(&c, "r", "tests::flaky", None, None, 1, 10, "ci/test", 100).unwrap(), 1);
        assert_eq!(flaky_test_record(&c, "r", "tests::flaky", Some("src/lib.rs"), Some(8), 2, 11, "ci/test", 200).unwrap(), 2);
        assert_eq!(flaky_test_record(&c, "r", "tests::other", None, None, 1, 11, "ci/test", 200).unwrap(), 1);
        assert_eq!(flaky_test_record(&c, "other", "tests::flaky", None, None, 1, 1, "ci/test", 300).unwrap(), 1, "per repo");
        drop(c);
        let c = open(d.path()).unwrap();
        let (count, retries, file, line): (i64, i64, Option<String>, Option<i64>) = c
            .query_row("SELECT count, retries, file, line FROM flaky_tests WHERE repo = 'r' AND test = 'tests::flaky'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        assert_eq!((count, retries, file.as_deref(), line), (2, 3, Some("src/lib.rs"), Some(8)));
    }

    #[test]
    fn quarantined_and_flaky_tests_are_listed_with_their_since_times() {
        // mf-wqy.2: quarantine keeps since-when across repeated failures, an owner's reason
        // wins, and the repo's list returns both quarantined and flaky tests.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let (q, new) = quarantine_add(&c, "r", None, "tests::slow", Some("src/a.rs"), Some(3), "main", None, None, Some(7), Some("ci/test"), 100).unwrap();
        assert!(new);
        assert_eq!((q.since, q.source.as_str(), q.file.as_deref(), q.line), (100, "main", Some("src/a.rs"), Some(3)));
        let (q, new) = quarantine_add(&c, "r", None, "tests::slow", Some("src/b.rs"), Some(9), "main", None, None, Some(8), Some("ci/test"), 200).unwrap();
        assert!(!new, "already quarantined");
        assert_eq!((q.since, q.file.as_deref(), q.line, q.last_run), (100, Some("src/b.rs"), Some(9), Some(8)));
        let (q, _) = quarantine_add(&c, "r", None, "tests::slow", None, None, "owner", Some("flaky disk"), Some("alex"), None, None, 300).unwrap();
        assert_eq!((q.since, q.source.as_str(), q.reason.as_deref(), q.actor.as_deref()), (100, "owner", Some("flaky disk"), Some("alex")));
        quarantine_set_issue(&c, "r", None, "tests::slow", "is-9").unwrap();
        flaky_test_record(&c, "r", "tests::slow", Some("src/a.rs"), Some(3), 1, 7, "ci/test", 90).unwrap();
        let list = quarantine_list(&c, "r").unwrap();
        assert_eq!((list.len(), list[0].issue.as_deref()), (1, Some("is-9")));
        let flaky = flaky_tests_list(&c, "r").unwrap();
        assert_eq!((flaky[0].test.as_str(), flaky[0].first_at, flaky[0].count), ("tests::slow", 90, 1));
        assert!(quarantine_remove(&c, "r", None, "tests::slow").unwrap());
        assert!(!quarantine_remove(&c, "r", None, "tests::slow").unwrap());
        assert!(quarantine_list(&c, "r").unwrap().is_empty());
    }

    #[test]
    fn workers_beat_and_are_forgotten() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        worker_beat(&c, "1:a", Some("s1"), 100).unwrap();
        worker_beat(&c, "2:b", None, 100).unwrap();
        worker_beat(&c, "1:a", Some("s1"), 160).unwrap();
        let w = workers(&c).unwrap();
        assert_eq!((w[0].id.as_str(), w[0].beat, w[0].serve.as_deref()), ("1:a", 160, Some("s1")));
        assert_eq!((w[1].id.as_str(), w[1].serve.as_deref()), ("2:b", None));
        worker_forget(&c, "2:b").unwrap();
        assert_eq!(workers(&c).unwrap().len(), 1);
    }

    #[test]
    fn a_commit_being_run_is_not_claimed_again_and_stale_claims_drop() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        spool_add(&c, &job(&"a".repeat(40))).unwrap();
        spool_add(&c, &job(&"a".repeat(40))).unwrap();
        spool_add(&c, &job(&"b".repeat(40))).unwrap();
        let (first, j) = spool_claim(&c, "old", i64::MAX).unwrap().unwrap();
        assert_eq!(j.sha, "a".repeat(40));
        let (_, j2) = spool_claim(&c, "old", i64::MAX).unwrap().unwrap();
        assert_eq!(j2.sha, "b".repeat(40), "the second job for a running commit waits");
        assert!(spool_claim(&c, "old", i64::MAX).unwrap().is_none());
        assert_eq!(spool_waiting(&c).unwrap().len(), 1);
        // A live peer's claims stay; a gone worker's go, and the waiting job stays.
        assert_eq!(spool_drop_claims_but(&c, &["new".into(), "old".into()]).unwrap(), 0);
        assert_eq!(spool_drop_claims_but(&c, &["new".into()]).unwrap(), 2);
        let _ = first;
        let (_, j3) = spool_claim(&c, "new", i64::MAX).unwrap().unwrap();
        assert_eq!(j3.sha, "a".repeat(40));
    }

    #[test]
    fn a_drain_in_turn_lets_what_was_queued_run_and_holds_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        spool_add(&c, &job(&"a".repeat(40))).unwrap();
        spool_add(&c, &job(&"b".repeat(40))).unwrap();
        let turn = spool_last_id(&c).unwrap();
        spool_add(&c, &job(&"c".repeat(40))).unwrap();
        assert_eq!(spool_unclaimed_upto(&c, turn).unwrap(), 2);
        let (_, a) = spool_claim(&c, "w", turn).unwrap().unwrap();
        let (_, b) = spool_claim(&c, "w", turn).unwrap().unwrap();
        assert_eq!((a.sha.as_str(), b.sha.as_str()), ("a".repeat(40).as_str(), "b".repeat(40).as_str()));
        assert!(spool_claim(&c, "w", turn).unwrap().is_none(), "c came after the turn: it waits");
        assert_eq!(spool_unclaimed_upto(&c, turn).unwrap(), 0);
        assert_eq!(spool_claim(&c, "w", i64::MAX).unwrap().unwrap().1.sha, "c".repeat(40));
        assert_eq!(spool_last_id(&open(tempfile::tempdir().unwrap().path()).unwrap()).unwrap(), 0);
    }

    #[test]
    fn a_put_back_waits_longer_each_time_up_to_ten_minutes() {
        // mf-61nw: a run whose repo mf can't write came round every ~10 s with no end.
        let d: Vec<i64> = (0..9).map(put_back_delay).collect();
        assert_eq!(d, [10, 20, 40, 80, 160, 320, 600, 600, 600]);
    }

    #[test]
    fn a_held_run_holds_no_drain_turn_and_never_waits_past_the_longest_delay() {
        // mf-61nw review: a held row below a deploy's turn kept before_turn > 0 for its whole
        // delay; and a wall clock stepped back would have held a row without bound.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        spool_add(&c, &job(&"a".repeat(40))).unwrap();
        let (id, _) = spool_claim(&c, "w", i64::MAX).unwrap().unwrap();
        spool_put_back(&c, id).unwrap().unwrap();
        let turn = spool_last_id(&c).unwrap();
        assert_eq!(spool_unclaimed_upto(&c, turn).unwrap(), 0, "a held run is no run the turn waits for");
        assert!(spool_claim(&c, "w", i64::MAX).unwrap().is_none(), "held");
        let now = chrono::Utc::now().timestamp();
        c.execute("UPDATE spool SET not_before = ?1", [now + 10_000]).unwrap();
        assert!(spool_held(&c, now).unwrap().is_empty(), "past the longest delay it isn't held");
        assert!(spool_claim(&c, "w", i64::MAX).unwrap().is_some(), "a wait past the longest delay (the clock stepped back) is over");
    }

    #[test]
    fn old_spool_files_and_the_run_counter_are_imported_once() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("spool")).unwrap();
        std::fs::create_dir_all(d.path().join("logs")).unwrap();
        std::fs::write(d.path().join("spool/20261129T100000.000000-aaaa.json"), serde_json::to_vec(&job(&"c".repeat(40))).unwrap()).unwrap();
        std::fs::write(d.path().join("logs/next-run"), "742").unwrap();
        let c = open(d.path()).unwrap();
        assert_eq!(spool_waiting(&c).unwrap().iter().map(|j| j.sha.clone()).collect::<Vec<_>>(), vec!["c".repeat(40)]);
        assert!(std::fs::read_dir(d.path().join("spool")).unwrap().next().is_none(), "the file is gone");
        assert_eq!(next_run(&c).unwrap(), 742, "numbering carries on");
        drop(c);
        let c = open(d.path()).unwrap();
        assert_eq!(spool_waiting(&c).unwrap().len(), 1, "imported once");
        assert_eq!(next_run(&c).unwrap(), 743);
    }

    #[test]
    fn package_ids_carry_on_from_next_id_and_never_repeat() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("packages")).unwrap();
        std::fs::write(d.path().join("packages/next-id"), "17").unwrap();
        let ids = std::sync::Mutex::new(vec![]);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let c = open(d.path()).unwrap();
                    for _ in 0..10 {
                        ids.lock().unwrap().push(next_package_id(&c, d.path()).unwrap());
                    }
                });
            }
        });
        let mut v = ids.into_inner().unwrap();
        v.sort();
        assert_eq!(v, (17..57).collect::<Vec<u64>>());
    }

    #[test]
    fn a_file_lock_serialises_racing_read_modify_writes() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("n");
        std::fs::write(&f, "0").unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..25 {
                        with_file_lock(&d.path().join(".lock"), || {
                            let n: u64 = std::fs::read_to_string(&f)?.parse()?;
                            std::fs::write(&f, (n + 1).to_string())?;
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "200");
    }

    /// Many connections opening a fresh root at once, as a busy server's requests do: none is
    /// refused as locked, and an old spool file is imported exactly once (seen in CI's gVisor box).
    #[test]
    fn many_connections_opening_a_fresh_root_at_once_all_succeed() {
        for _ in 0..5 {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("spool")).unwrap();
            std::fs::write(d.path().join("spool/20261130T000000.000000-aaaa.json"), serde_json::to_vec(&job(&"d".repeat(40))).unwrap()).unwrap();
            std::thread::scope(|s| {
                for _ in 0..12 {
                    s.spawn(|| {
                        open(d.path()).unwrap();
                    });
                }
            });
            assert_eq!(spool_waiting(&open(d.path()).unwrap()).unwrap().len(), 1, "imported once");
        }
    }

    #[test]
    fn a_snapshot_is_a_working_copy() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        let t = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let o = tempfile::tempdir().unwrap();
        snapshot(d.path(), &o.path().join(FILE)).unwrap();
        assert!(snapshot(d.path(), &o.path().join(FILE)).is_err(), "never overwrites");
        assert!(Root::new(o.path()).users().unwrap().lookup(&t).is_some());
    }

    #[test]
    fn spawned_boxes_are_recorded_until_they_end_and_a_taken_over_run_stays_claimed() {
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        let b = SpawnBox {
            secret: "s3cret".into(), worker: "old:gone".into(), run_id: "run_01x".into(), repo: "r".into(), git_ref: "refs/heads/agent/x".into(),
            sha: "a".repeat(40), run: 7, job: "ci/test".into(), log: "/logs/7.log".into(), timeout_s: 60, started: 10,
            dir: "/work/box".into(), tarball: Some("/work/box.tar".into()), result: None, out: Some("/work/out.tar".into()), job_box: true,
            name: Some("mf-ci-x".into()), fetched: true,
            node: None,
            retry_of: None,
        };
        spawn_box_add(&c, &b).unwrap();
        assert_eq!(spawn_boxes(&c).unwrap(), vec![b.clone()]);
        // An end matched by name can give the run id. The feed wins over that report, but a
        // duplicate post or report cannot change the first feed exit.
        spawn_box_end(&c, &b.secret, 7, Some("first"), false, Some("run_01known")).unwrap();
        assert_eq!(spawn_boxes(&c).unwrap()[0].run_id, "run_01known");
        assert_eq!(spawn_box_ends(&c).unwrap()[&b.secret], (7, false));
        spawn_box_end(&c, &b.secret, 0, Some("feed"), true, None).unwrap();
        spawn_box_end(&c, &b.secret, 7, None, false, None).unwrap();
        spawn_box_end(&c, &b.secret, 8, None, true, None).unwrap();
        assert_eq!(spawn_box_ends(&c).unwrap()[&b.secret], (0, true));
        assert_eq!(spawn_boxes(&c).unwrap()[0].node.as_deref(), Some("feed"));
        // A spawn retried for room keeps the secret but inherits neither run id nor exit.
        spawn_box_add(&c, &SpawnBox { run_id: "run_01y".into(), started: 11, ..b.clone() }).unwrap();
        assert_eq!(spawn_boxes(&c).unwrap()[0].run_id, "run_01y");
        assert!(spawn_box_ends(&c).unwrap().is_empty());
        // A run taken over keeps its spool row, now this worker's.
        spool_add(&c, &Job { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: b.sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None }).unwrap();
        let (id, _) = spool_claim(&c, "old:gone", i64::MAX).unwrap().unwrap();
        assert_eq!(spool_reassign(&c, "r", &b.sha, "new:here").unwrap(), Some(id));
        assert_eq!(spool_drop_claims_but(&c, &["new:here".into()]).unwrap(), 0, "the taken-over run's claim stays");
        spawn_box_remove(&c, &b.secret).unwrap();
        assert!(spawn_boxes(&c).unwrap().is_empty());
    }

    #[test]
    fn a_spawn_box_row_an_older_mf_wrote_reads_as_fetched_with_no_name() {
        // Rollback-safe columns (mf-hg1.3 review round 2): an older mf writes neither `name` nor
        // `fetched`, so both are NULL there; adoption reads fetched as the old assumption, true.
        let d = tempfile::tempdir().unwrap();
        let c = open(d.path()).unwrap();
        c.execute(
            "INSERT INTO spawn_boxes (secret, worker, run_id, repo, git_ref, sha, run, job, log, timeout_s, started, dir, tarball, result, out, job_box)
             VALUES ('old', 'old:gone', 'run_old', 'r', 'refs/heads/agent/x', 'a', 7, 'ci/test', '/l', 60, 10, '/d', NULL, NULL, NULL, 1)",
            [],
        )
        .unwrap();
        let rows = spawn_boxes(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].name.as_deref(), rows[0].fetched, rows[0].run_id.as_str()), (None, true, "run_old"));
    }
}

// ---- CI's spool and run numbers (mf-chb.1, step 2) ----
//
// A pushed commit waiting for a worker is a row; a worker claims one with a single transaction, so
// two workers (or two processes) never take the same job, and a commit is never run twice at once.
// A finished job's row is deleted. Run numbers come from one counter, incremented in place.

use crate::hooks::Job;

/// Spool files left by an older mf (spool/*.json) become rows, once; logs/next-run seeds the run
/// counter. The files are removed as they are imported.
fn import_spool_files(c: &Connection, root: &Path) -> Result<()> {
    let dir = root.join("spool");
    let mut files: Vec<std::path::PathBuf> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect(),
        Err(_) => vec![],
    };
    files.sort();
    for f in files {
        // Claim the file first (a rename is atomic): two connections opening at once must not
        // both import it, or the job would be queued twice.
        let claimed = f.with_extension(format!("importing.{}", std::process::id()));
        match std::fs::rename(&f, &claimed) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("claiming {}", f.display())),
        }
        match std::fs::read(&claimed).ok().and_then(|b| serde_json::from_slice::<Job>(&b).ok()) {
            Some(job) => spool_add(c, &job)?,
            None => eprintln!("mf: dropping unreadable spool file {}", f.display()),
        }
        std::fs::remove_file(&claimed).with_context(|| format!("removing {} after importing it", claimed.display()))?;
    }
    let next = root.join("logs").join("next-run");
    if let Some(n) = std::fs::read_to_string(&next).ok().and_then(|s| s.trim().parse::<i64>().ok()) {
        c.execute("INSERT INTO counters (name, value) VALUES ('run', ?1) ON CONFLICT(name) DO UPDATE SET value = max(value, ?1)", [n])?;
        match std::fs::rename(&next, root.join("logs").join("next-run.imported")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Queue a commit's CI.
pub fn spool_add(c: &Connection, job: &Job) -> Result<()> {
    c.execute(
        "INSERT INTO spool (repo, git_ref, sha, pushed_by, on_behalf_of, added, scheduled, candidate) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![job.repo, job.git_ref, job.sha, job.pushed_by, job.on_behalf_of, chrono::Utc::now().to_rfc3339(), (!job.scheduled.is_empty()).then(|| job.scheduled.join(",")), job.candidate],
    )?;
    Ok(())
}

/// Queue a branch head's CI unless a row for it waits or runs already, in one statement
/// (mf-zz6b): true when it queued it.
pub fn spool_add_missing(c: &Connection, job: &Job) -> Result<bool> {
    let n = c.execute(
        "INSERT INTO spool (repo, git_ref, sha, pushed_by, on_behalf_of, added) SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE NOT EXISTS (SELECT 1 FROM spool WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3)",
        params![job.repo, job.git_ref, job.sha, job.pushed_by, job.on_behalf_of, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(n > 0)
}

fn job_row(r: &rusqlite::Row) -> rusqlite::Result<(i64, Job)> {
    let scheduled: Option<String> = r.get(6)?;
    let scheduled = scheduled.map(|s| s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    Ok((r.get(0)?, Job { repo: r.get(1)?, git_ref: r.get(2)?, sha: r.get(3)?, pushed_by: r.get(4)?, on_behalf_of: r.get(5)?, scheduled, candidate: r.get(7)? }))
}

/// The order runs leave the spool: those moved first (`--first`, newest move first), then main's
/// and merge-queue candidates' runs, then branches', each oldest first (Alex 2026-12-12: the merge
/// queue's batch waited 48 min for a run slot behind branch runs).
/// A spool row that may be taken now (mf-61nw): not put back to wait, or its wait over, or a wait
/// past the longest put_back_delay gives (the clock stepped back): never held without bound.
const DUE: &str = "(not_before IS NULL OR not_before <= CAST(strftime('%s', 'now') AS INTEGER) OR not_before > CAST(strftime('%s', 'now') AS INTEGER) + 600)";

const SPOOL_ORDER: &str = "first_at IS NULL, first_at DESC, NOT (git_ref = 'refs/heads/main' OR pushed_by = 'mf-queue'), id";

/// The first waiting job in [`SPOOL_ORDER`] whose commit no one is running, claimed for `me` in one
/// transaction.
pub fn spool_claim(c: &Connection, me: &str, upto: i64) -> Result<Option<(i64, Job)>> {
    spool_claim_of(c, me, upto, None)
}

/// [`spool_claim`], of only the commits `only` names as (repo, sha) when given (mf-ivaz: the runs
/// a drain lets through).
pub fn spool_claim_of(c: &Connection, me: &str, upto: i64, only: Option<&[(String, String)]>) -> Result<Option<(i64, Job)>> {
    let only_sql = match only {
        None => String::new(),
        Some([]) => return Ok(None),
        Some(o) => format!(" AND (s.repo || '@' || s.sha) IN ({})", (0..o.len()).map(|i| format!("?{}", i + 2)).collect::<Vec<_>>().join(", ")),
    };
    let mut args: Vec<rusqlite::types::Value> = vec![upto.into()];
    args.extend(only.into_iter().flatten().map(|(r, s)| rusqlite::types::Value::from(format!("{r}@{s}"))));
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> Result<Option<(i64, Job)>> {
        let next = c
            .query_row(
                &format!("SELECT id, repo, git_ref, sha, pushed_by, on_behalf_of, scheduled, candidate FROM spool s
                 WHERE claimed_by IS NULL AND s.id <= ?1{only_sql}
                   AND {DUE}
                   AND NOT EXISTS (SELECT 1 FROM spool t WHERE t.claimed_by IS NOT NULL AND t.repo = s.repo AND t.sha = s.sha)
                 ORDER BY {SPOOL_ORDER} LIMIT 1"),
                rusqlite::params_from_iter(args),
                job_row,
            )
            .optional()?;
        if let Some((id, _)) = &next {
            c.execute("UPDATE spool SET claimed_by = ?1 WHERE id = ?2", params![me, id])?;
        }
        Ok(next)
    })();
    match r {
        Ok(v) => {
            c.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// A claimed job goes back to waiting, in its own row (mf-w82b: the dispatcher had no thread for it).
pub fn spool_unclaim(c: &Connection, id: i64) -> Result<()> {
    c.execute("UPDATE spool SET claimed_by = NULL WHERE id = ?1", [id])?;
    Ok(())
}

/// A claimed run that ended in an error of mf's own goes back to waiting, at the back of the spool,
/// its `failures` counted (mf-my3c). At the back on purpose: a `--first` (first_at) is dropped, so a
/// run that keeps failing doesn't hold the front. Returns how many times it had failed before; None when the row
/// is gone already (its run released it with a verdict).
///
/// It is taken again no sooner than put_back_delay(failures) from now (mf-61nw): a run that fails
/// on a repo mf can't write (a lock no one releases) would otherwise come round every few seconds,
/// each time holding the note writes of every repo for its tries.
pub fn spool_put_back(c: &Connection, id: i64) -> Result<Option<i64>> {
    let Some(failures) = c.query_row("SELECT failures FROM spool WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional()? else { return Ok(None) };
    let not_before = chrono::Utc::now().timestamp() + put_back_delay(failures);
    c.execute_batch("SAVEPOINT put_back")?;
    let moved = c
        .execute(
            "INSERT INTO spool (repo, git_ref, sha, pushed_by, on_behalf_of, added, claimed_by, first_at, scheduled, requeues, failures, not_before, candidate, lineage)
             SELECT repo, git_ref, sha, pushed_by, on_behalf_of, added, NULL, NULL, scheduled, requeues, failures + 1, ?2, candidate, COALESCE(lineage, id) FROM spool WHERE id = ?1",
            params![id, not_before],
        )
        .and_then(|_| c.execute("DELETE FROM spool WHERE id = ?1", [id]));
    match moved {
        Ok(_) => c.execute_batch("RELEASE put_back")?,
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK TO put_back; RELEASE put_back");
            return Err(e.into());
        }
    }
    Ok(Some(failures))
}

/// Identity of the original spool entry. Only putting that entry back carries the identity to
/// another row; a fresh request at the same ref and SHA always gets a different one.
pub fn spool_lineage(c: &Connection, id: i64) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(lineage, id) FROM spool WHERE id = ?1", [id], |r| r.get(0))?)
}

/// How long a run put back after its `failures`-th failure waits, in seconds (mf-61nw): 10 s,
/// doubling each time, at most 10 minutes.
pub fn put_back_delay(failures: i64) -> i64 {
    (10i64 << failures.clamp(0, 6)).min(600)
}

/// A run put back that waits before it may be taken again (mf-61nw), for /api/ci/drain.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub repo: String,
    pub sha: String,
    pub git_ref: String,
    pub failures: i64,
    /// Unix seconds.
    pub not_before: i64,
}

/// The runs put back that wait now, oldest first.
pub fn spool_held(c: &Connection, now: i64) -> Result<Vec<Held>> {
    let mut st = c.prepare("SELECT repo, sha, git_ref, failures, not_before FROM spool WHERE claimed_by IS NULL AND not_before > ?1 AND not_before <= ?1 + 600 ORDER BY id")?;
    let v = st.query_map([now], |r| Ok(Held { repo: r.get(0)?, sha: r.get(1)?, git_ref: r.get(2)?, failures: r.get(3)?, not_before: r.get(4)? }))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// How many times spool row `id`'s run failed on mf's own error (mf-my3c); None without the row.
pub fn spool_failures(c: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(c.query_row("SELECT failures FROM spool WHERE id = ?1", [id], |r| r.get(0)).optional()?)
}

/// A claimed job is done (or given up): its row goes.
pub fn spool_done(c: &Connection, id: i64) -> Result<()> {
    c.execute("DELETE FROM spool WHERE id = ?1", [id])?;
    Ok(())
}

/// Jobs waiting for a worker, oldest first (claimed ones aren't waiting).
/// The spool's newest entry's id (0 when it's empty): where a queued drain's turn is.
pub fn spool_last_id(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(MAX(id), 0) FROM spool", [], |r| r.get(0))?)
}

/// When each spooled commit was first queued, (repo, sha) -> RFC 3339: for how long it's waited.
pub fn spool_since(c: &Connection) -> Result<std::collections::HashMap<(String, String), String>> {
    let mut st = c.prepare("SELECT repo, sha, MIN(added) FROM spool GROUP BY repo, sha")?;
    let v = st.query_map([], |r| Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// Record one test that passed only on retry in a run, returning its count in this repo over
/// time (mf-wqy.1).
#[allow(clippy::too_many_arguments)]
pub fn flaky_test_record(c: &Connection, repo: &str, test: &str, file: Option<&str>, line: Option<u64>, retries: u64, run: u64, job: &str, at: i64) -> Result<u64> {
    let n: i64 = c.query_row(
        "INSERT INTO flaky_tests (repo, test, file, line, count, retries, first_at, last_at, last_run, last_job)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6, ?7, ?8)
         ON CONFLICT(repo, test) DO UPDATE SET
           file = COALESCE(excluded.file, flaky_tests.file),
           line = COALESCE(excluded.line, flaky_tests.line),
           count = flaky_tests.count + 1,
           retries = flaky_tests.retries + excluded.retries,
           last_at = excluded.last_at,
           last_run = excluded.last_run,
           last_job = excluded.last_job
         RETURNING count",
        rusqlite::params![repo, test, file, line.map(|l| l as i64), retries as i64, at, run as i64, job],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// One flaky test as the repo's list shows it (mf-wqy.1).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FlakyTest {
    pub repo: String,
    pub test: String,
    pub file: Option<String>,
    pub line: Option<u64>,
    pub count: u64,
    pub retries: u64,
    pub first_at: i64,
    pub last_at: i64,
    pub last_run: u64,
    pub last_job: String,
}

/// Every flaky test recorded for `repo`, most frequent first.
pub fn flaky_tests_list(c: &Connection, repo: &str) -> Result<Vec<FlakyTest>> {
    let mut st = c.prepare("SELECT repo, test, file, line, count, retries, first_at, last_at, last_run, last_job FROM flaky_tests WHERE repo = ?1 ORDER BY count DESC, test")?;
    let rows = st.query_map([repo], |r| {
        Ok(FlakyTest {
            repo: r.get(0)?,
            test: r.get(1)?,
            file: r.get(2)?,
            line: r.get::<_, Option<i64>>(3)?.map(|n| n as u64),
            count: r.get::<_, i64>(4)? as u64,
            retries: r.get::<_, i64>(5)? as u64,
            first_at: r.get(6)?,
            last_at: r.get(7)?,
            last_run: r.get::<_, i64>(8)? as u64,
            last_job: r.get(9)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One quarantined test (mf-wqy.2): a test failing on main or marked by an owner, which warns
/// instead of failing a batch until it passes on main again.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct QuarantinedTest {
    pub repo: String,
    pub test: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classname: Option<String>,
    pub file: Option<String>,
    pub line: Option<u64>,
    pub since: i64,
    pub last_at: i64,
    pub count: u64,
    pub last_run: Option<u64>,
    pub last_job: Option<String>,
    pub source: String,
    pub reason: Option<String>,
    pub issue: Option<String>,
    pub actor: Option<String>,
}

const QUARANTINED_COLS: &str = "repo, test, classname, file, line, since, last_at, count, last_run, last_job, source, reason, issue, actor";

fn quarantined_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QuarantinedTest> {
    let classname: String = r.get(2)?;
    Ok(QuarantinedTest {
        repo: r.get(0)?,
        test: r.get(1)?,
        classname: (!classname.is_empty()).then_some(classname),
        file: r.get(3)?,
        line: r.get::<_, Option<i64>>(4)?.map(|n| n as u64),
        since: r.get(5)?,
        last_at: r.get(6)?,
        count: r.get::<_, i64>(7)? as u64,
        last_run: r.get::<_, Option<i64>>(8)?.map(|n| n as u64),
        last_job: r.get(9)?,
        source: r.get(10)?,
        reason: r.get(11)?,
        issue: r.get(12)?,
        actor: r.get(13)?,
    })
}

fn classname_key(classname: Option<&str>) -> &str {
    classname.filter(|c| !c.is_empty()).unwrap_or("")
}

/// One quarantined test, if the repo has it (a test name is keyed also by its classname).
pub fn quarantine_get(c: &Connection, repo: &str, classname: Option<&str>, test: &str) -> Result<Option<QuarantinedTest>> {
    let q = format!("SELECT {QUARANTINED_COLS} FROM quarantined_tests WHERE repo = ?1 AND classname = ?2 AND test = ?3");
    Ok(c.query_row(&q, params![repo, classname_key(classname), test], quarantined_row).optional()?)
}

/// Every quarantined test for `repo`, oldest first.
pub fn quarantine_list(c: &Connection, repo: &str) -> Result<Vec<QuarantinedTest>> {
    let q = format!("SELECT {QUARANTINED_COLS} FROM quarantined_tests WHERE repo = ?1 ORDER BY since, classname, test");
    let mut st = c.prepare(&q)?;
    let rows = st.query_map([repo], quarantined_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Quarantine `test` for `repo`, or refresh where/when it was last seen. Returns the row and
/// whether it was newly quarantined (its since-when and owner's reason are kept across failures).
/// A run failure (run is Some) counts one more failure of the quarantined test; an owner marking
/// it counts none.
#[allow(clippy::too_many_arguments)]
pub fn quarantine_add(c: &Connection, repo: &str, classname: Option<&str>, test: &str, file: Option<&str>, line: Option<u64>, source: &str, reason: Option<&str>, actor: Option<&str>, run: Option<u64>, job: Option<&str>, at: i64) -> Result<(QuarantinedTest, bool)> {
    let cn = classname_key(classname);
    let was = quarantine_get(c, repo, classname, test)?.is_some();
    let failures = i64::from(run.is_some());
    let since_ms = chrono::Utc::now().timestamp_millis();
    c.execute(
        "INSERT INTO quarantined_tests (repo, test, classname, file, line, since, last_at, count, last_run, last_job, source, reason, issue, actor, since_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13)
         ON CONFLICT(repo, classname, test) DO UPDATE SET
           file = COALESCE(excluded.file, quarantined_tests.file),
           line = COALESCE(excluded.line, quarantined_tests.line),
           last_at = excluded.last_at,
           count = quarantined_tests.count + excluded.count,
           last_run = COALESCE(excluded.last_run, quarantined_tests.last_run),
           last_job = COALESCE(excluded.last_job, quarantined_tests.last_job),
           reason = CASE WHEN quarantined_tests.reason IS NULL OR excluded.source = 'owner' THEN COALESCE(excluded.reason, quarantined_tests.reason) ELSE quarantined_tests.reason END,
           source = CASE WHEN quarantined_tests.source = 'owner' THEN 'owner' ELSE excluded.source END,
           actor = COALESCE(excluded.actor, quarantined_tests.actor)",
        params![repo, test, cn, file, line.map(|l| l as i64), at, failures, run.map(|r| r as i64), job, source, reason, actor, since_ms],
    )?;
    Ok((quarantine_get(c, repo, classname, test)?.expect("just inserted"), !was))
}

/// Count another failure of an already quarantined test (on a branch or batch too), recording
/// where it last failed. None if it is not quarantined.
#[allow(clippy::too_many_arguments)]
pub fn quarantine_failed(c: &Connection, repo: &str, classname: Option<&str>, test: &str, file: Option<&str>, line: Option<u64>, run: u64, job: &str, at: i64) -> Result<Option<QuarantinedTest>> {
    let cn = classname_key(classname);
    let changed = c.execute(
        "UPDATE quarantined_tests SET file = COALESCE(?4, file), line = COALESCE(?5, line), last_at = ?6, count = count + 1, last_run = ?7, last_job = ?8
         WHERE repo = ?1 AND classname = ?2 AND test = ?3",
        params![repo, cn, test, file, line.map(|l| l as i64), at, run as i64, job],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    quarantine_get(c, repo, classname, test)
}

pub fn quarantine_set_issue(c: &Connection, repo: &str, classname: Option<&str>, test: &str, issue: &str) -> Result<()> {
    c.execute(
        "UPDATE quarantined_tests SET issue = ?4 WHERE repo = ?1 AND classname = ?2 AND test = ?3",
        params![repo, classname_key(classname), test, issue],
    )?;
    Ok(())
}

/// Lift `test`'s quarantine (it passes on main again, or an owner lifts it). True if it was there.
pub fn quarantine_remove(c: &Connection, repo: &str, classname: Option<&str>, test: &str) -> Result<bool> {
    Ok(c.execute(
        "DELETE FROM quarantined_tests WHERE repo = ?1 AND classname = ?2 AND test = ?3",
        params![repo, classname_key(classname), test],
    )? > 0)
}

/// Record that job `job` of run `run` passed `test` cleanly (without a retry) on `tree` (mf-v7q1):
/// a branch or queue candidate's report main may take over. `started_ms` is when the run started;
/// a taken-over pass lifts only marks set before that.
#[allow(clippy::too_many_arguments)]
pub fn clean_pass_add(c: &Connection, repo: &str, tree: &str, run: u64, job: &str, classname: Option<&str>, test: &str, started_ms: i64, at: i64) -> Result<()> {
    c.execute(
        "INSERT INTO clean_passes (repo, tree, run, job, classname, test, started_ms, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(repo, tree, run, job, classname, test) DO UPDATE SET started_ms = excluded.started_ms, at = excluded.at",
        params![repo, tree, run as i64, job, classname_key(classname), test, started_ms, at],
    )?;
    Ok(())
}

/// Lifts the quarantine marks a taken-over pass proves fixed (mf-v7q1): clean passes of job `job`
/// of run `run` on `tree` whose run started after the mark was set. Removes those marks and every
/// clean-pass record for this run, job and tree (a record is used once, and old passes lift nothing).
pub fn clean_pass_lift(c: &Connection, repo: &str, tree: &str, run: u64, job: &str) -> Result<Vec<(Option<String>, String)>> {
    let mut st = c.prepare(
        "SELECT p.classname, p.test FROM clean_passes p JOIN quarantined_tests q
           ON q.repo = p.repo AND q.classname = p.classname AND q.test = p.test
         WHERE p.repo = ?1 AND p.tree = ?2 AND p.run = ?3 AND p.job = ?4
           AND p.started_ms > COALESCE(q.since_ms, q.since * 1000)",
    )?;
    let lifted: Vec<(Option<String>, String)> = st
        .query_map(params![repo, tree, run as i64, job], |r| {
            let cn: String = r.get(0)?;
            Ok(((!cn.is_empty()).then_some(cn), r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (classname, test) in &lifted {
        c.execute(
            "DELETE FROM quarantined_tests WHERE repo = ?1 AND classname = ?2 AND test = ?3",
            params![repo, classname_key(classname.as_deref()), test],
        )?;
    }
    c.execute(
        "DELETE FROM clean_passes WHERE repo = ?1 AND tree = ?2 AND run = ?3 AND job = ?4",
        params![repo, tree, run as i64, job],
    )?;
    Ok(lifted)
}

/// Removes clean-pass records older than `before` (unix seconds), with the run's expired logs.
pub fn clean_passes_prune(c: &Connection, before: i64) -> Result<usize> {
    Ok(c.execute("DELETE FROM clean_passes WHERE at < ?1", params![before])?)
}

/// The number of tests in the last passing main run of `job` for `repo`, if one was recorded.
pub fn main_test_count(c: &Connection, repo: &str, job: &str) -> Result<Option<u64>> {
    let n: Option<i64> = c.query_row("SELECT tests FROM main_test_counts WHERE repo = ?1 AND job = ?2", params![repo, job], |r| r.get(0)).optional()?;
    Ok(n.map(|n| n.max(0) as u64))
}

/// Record the number of tests a passing main run of `job` reported (never a converted pass).
pub fn main_test_count_set(c: &Connection, repo: &str, job: &str, tests: u64, run: u64, at: i64) -> Result<()> {
    c.execute(
        "INSERT INTO main_test_counts (repo, job, tests, run, at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(repo, job) DO UPDATE SET tests = excluded.tests, run = excluded.run, at = excluded.at",
        params![repo, job, tests as i64, run as i64, at],
    )?;
    Ok(())
}

/// A passed run's waiting and running times, seconds, for estimates (never as one total, Alex
/// 2026-12-06): waiting is in the queue and for room for its boxes; running is from its first box
/// starting to its end. Only a repo's newest 50 of each kind are kept. The `main` column holds the
/// kind: [RUN_BRANCH], [RUN_MAIN] or [RUN_QUEUE].
pub fn run_time_add(c: &Connection, repo: &str, kind: i64, wait_s: u64, run_s: u64, at: i64) -> Result<()> {
    c.execute("INSERT INTO run_times (repo, main, wait_s, run_s, at) VALUES (?1, ?2, ?3, ?4, ?5)", rusqlite::params![repo, kind, wait_s as i64, run_s as i64, at])?;
    c.execute(
        "DELETE FROM run_times WHERE repo = ?1 AND main = ?2 AND rowid NOT IN (SELECT rowid FROM run_times WHERE repo = ?1 AND main = ?2 ORDER BY at DESC LIMIT 50)",
        rusqlite::params![repo, kind],
    )?;
    Ok(())
}

/// The running times of a job's passes (mf-pg06.8), for "usually N min": only passes that ran
/// (never a kept one), GitHub's apart from our own boxes', whose times differ a lot. Only a job's
/// newest 20 of each are kept. An older mf after a rollback neither reads nor writes the table,
/// which stays as it was.
pub fn job_time_add(c: &Connection, repo: &str, job: &str, github: bool, ran_s: u64, at: i64) -> Result<()> {
    c.execute("INSERT INTO job_times (repo, job, github, ran_s, at) VALUES (?1, ?2, ?3, ?4, ?5)", rusqlite::params![repo, job, github, ran_s as i64, at])?;
    c.execute(
        "DELETE FROM job_times WHERE repo = ?1 AND job = ?2 AND github = ?3 AND rowid NOT IN (SELECT rowid FROM job_times WHERE repo = ?1 AND job = ?2 AND github = ?3 ORDER BY at DESC, rowid DESC LIMIT 20)",
        rusqlite::params![repo, job, github],
    )?;
    Ok(())
}

/// How long each of `repo`'s jobs usually runs in our own boxes: the median of its kept passes,
/// once it has 3.
pub fn job_times_usual(c: &Connection, repo: &str) -> Result<std::collections::HashMap<String, u64>> {
    let mut st = c.prepare("SELECT job, ran_s FROM job_times WHERE repo = ?1 AND github = 0")?;
    let mut by: std::collections::HashMap<String, Vec<u64>> = Default::default();
    for r in st.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64)))? {
        let (job, s) = r?;
        by.entry(job).or_default().push(s);
    }
    Ok(by.into_iter().filter(|(_, v)| v.len() >= 3).map(|(job, mut v)| {
        v.sort_unstable();
        (job, v[v.len() / 2])
    }).collect())
}

/// A job box's mean memory in MiB (mf-a0a). Only a job's newest 20 are kept.
pub fn job_memory_add(c: &Connection, repo: &str, job: &str, mean_mb: u64, at: i64) -> Result<()> {
    c.execute("INSERT INTO job_memory (repo, job, mean_mb, at) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![repo, job, mean_mb as i64, at])?;
    c.execute(
        "DELETE FROM job_memory WHERE repo = ?1 AND job = ?2 AND rowid NOT IN (SELECT rowid FROM job_memory WHERE repo = ?1 AND job = ?2 ORDER BY at DESC LIMIT 20)",
        rusqlite::params![repo, job],
    )?;
    Ok(())
}

/// What a job's next box reserves, MiB (mf-a0a, Alex 2026-12-13: "reserve mean, limit to worst
/// case"): the mean of its newest 5 means, a quarter more, rounded up to 256 MiB, at least 1 GiB
/// (mf's zone reserves 1g, and wicket refuses a child reserving less than its parent zone); None
/// until it has 3, so a new job reserves its whole limit as before.
pub fn job_memory_reserve(c: &Connection, repo: &str, job: &str) -> Result<Option<u64>> {
    let mut st = c.prepare("SELECT mean_mb FROM job_memory WHERE repo = ?1 AND job = ?2 ORDER BY at DESC LIMIT 5")?;
    let v: Vec<u64> = st.query_map(rusqlite::params![repo, job], |r| Ok(r.get::<_, i64>(0)? as u64))?.collect::<rusqlite::Result<_>>()?;
    if v.len() < 3 {
        return Ok(None);
    }
    let mean = v.iter().sum::<u64>() / v.len() as u64;
    Ok(Some((mean * 5 / 4).div_ceil(256).max(4) * 256))
}

/// When the queue first saw a failed batch run (repo, candidate), and whether it is first seeing it
/// now (mf-26o). Kept a week.
pub fn queue_failure_seen(c: &Connection, repo: &str, sha: &str, now: i64) -> Result<(bool, i64)> {
    let fresh = c.execute("INSERT OR IGNORE INTO queue_failure_seen (repo, sha, at) VALUES (?1, ?2, ?3)", rusqlite::params![repo, sha, now])? == 1;
    let at: i64 = c.query_row("SELECT at FROM queue_failure_seen WHERE repo = ?1 AND sha = ?2", rusqlite::params![repo, sha], |r| r.get(0))?;
    c.execute("DELETE FROM queue_failure_seen WHERE at < ?1", [now - 7 * 86400])?;
    Ok((fresh, at))
}

/// Whether (repo, branch, head, main) has already been told its approved branch conflicts with
/// main (mf-wbi.2). Kept a month, across restarts.
pub fn behind_main_told(c: &Connection, repo: &str, git_ref: &str, head: &str, main: &str) -> Result<bool> {
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM behind_main_seen WHERE repo = ?1 AND git_ref = ?2 AND head = ?3 AND main = ?4",
        rusqlite::params![repo, git_ref, head, main],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Mark (repo, branch, head, main) as told, only after its message is queued for send (mf-wbi.2):
/// a missing owner or wicket identity must leave it to be retried for the same main move.
/// Claims the (repo, ref, head, main) told mark in one statement: true for the one caller that
/// inserted it, false when it was already there (mf-msr9).
pub fn claim_behind_main(c: &Connection, repo: &str, git_ref: &str, head: &str, main: &str, now: i64) -> Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO behind_main_seen (repo, git_ref, head, main, at) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![repo, git_ref, head, main, now],
    )?;
    Ok(n == 1)
}

/// Claims the told record of a branch's conflict in one statement (mf-msr9): true for the caller
/// that wrote it (new, or a different head or files than the record), false when it already said so.
pub fn claim_conflict_told(c: &Connection, repo: &str, git_ref: &str, head: &str, files: &str, now: i64) -> Result<bool> {
    let n = c.execute(
        "INSERT INTO conflict_told (repo, git_ref, head, files, at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(repo, git_ref) DO UPDATE SET head = excluded.head, files = excluded.files, at = excluded.at
         WHERE conflict_told.head != excluded.head OR conflict_told.files != excluded.files",
        rusqlite::params![repo, git_ref, head, files, now],
    )?;
    Ok(n == 1)
}

pub fn mark_behind_main_seen(c: &Connection, repo: &str, git_ref: &str, head: &str, main: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO behind_main_seen (repo, git_ref, head, main, at) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![repo, git_ref, head, main, now],
    )?;
    c.execute("DELETE FROM behind_main_seen WHERE at < ?1", [now - 30 * 86400])?;
    Ok(())
}

/// The conflicting files a branch head was last told of (mf-agda), joined by newlines: None when
/// that head has no record (never told, or since clean or pushed again).
pub fn conflict_told(c: &Connection, repo: &str, git_ref: &str, head: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT files FROM conflict_told WHERE repo = ?1 AND git_ref = ?2 AND head = ?3", rusqlite::params![repo, git_ref, head], |r| r.get(0)).optional()?)
}

/// Records the files a branch head conflicts on (`Some`, once its notice is queued or when it was
/// already conflicting on them), or forgets the branch once it merges cleanly (`None`), so its next
/// conflict is told (mf-agda).
pub fn set_conflict_told(c: &Connection, repo: &str, git_ref: &str, head: &str, files: Option<&str>, now: i64) -> Result<()> {
    match files {
        Some(f) => c.execute(
            "INSERT INTO conflict_told (repo, git_ref, head, files, at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo, git_ref) DO UPDATE SET head = excluded.head, files = excluded.files, at = excluded.at",
            rusqlite::params![repo, git_ref, head, f, now],
        )?,
        None => c.execute("DELETE FROM conflict_told WHERE repo = ?1 AND git_ref = ?2", rusqlite::params![repo, git_ref])?,
    };
    c.execute("DELETE FROM conflict_told WHERE at < ?1", [now - 30 * 86400])?;
    Ok(())
}

/// Whether an approved green unqueued head has already had its merge-ready notice sent
/// (mf-wbi.4). Kept a month, across restarts.
pub fn merge_ready_told(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<bool> {
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM merge_ready_seen WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3",
        rusqlite::params![repo, git_ref, sha],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Mark an approved green unqueued head as told, only after its message is queued for send
/// (mf-wbi.4): a missing gateway or unlinked reviewer/owner leaves it to be retried on the next tick.
pub fn mark_merge_ready_seen(c: &Connection, repo: &str, git_ref: &str, sha: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO merge_ready_seen (repo, git_ref, sha, at) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![repo, git_ref, sha, now],
    )?;
    c.execute("DELETE FROM merge_ready_seen WHERE at < ?1", [now - 30 * 86400])?;
    Ok(())
}

/// Whether the head was told it waits for a passkey with no ask to link to (mf-o17n review): kept
/// apart from `merge_ready_told`, so the notice with the link still goes out once an ask works.
/// Stored in merge_ready_seen under the head's sha with a suffix no sha has.
pub fn passkey_wait_told(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<bool> {
    merge_ready_told(c, repo, git_ref, &format!("{sha} no-link"))
}

/// Marks `passkey_wait_told`.
pub fn mark_passkey_wait_told(c: &Connection, repo: &str, git_ref: &str, sha: &str, now: i64) -> Result<()> {
    mark_merge_ready_seen(c, repo, git_ref, &format!("{sha} no-link"), now)
}

/// A branch's own run, as pushed.
pub const RUN_BRANCH: i64 = 0;
/// A run of main.
pub const RUN_MAIN: i64 = 1;
/// A merge queue candidate's run, which runs the `on: merge_queue` jobs too: counted apart, as it
/// usually takes longer than the branch's own.
pub const RUN_QUEUE: i64 = 2;

/// How long a run usually waits and then runs, seconds, per (repo, kind): each the median of its
/// newest 20 passed runs, once it has 3.
pub fn run_time_typical(c: &Connection) -> Result<std::collections::HashMap<(String, i64), (u64, u64)>> {
    let mut st = c.prepare("SELECT repo, main, wait_s, run_s FROM run_times ORDER BY at DESC")?;
    let mut by: std::collections::HashMap<(String, i64), (Vec<u64>, Vec<u64>)> = Default::default();
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64)))? {
        let (repo, main, w, run) = r?;
        let v = by.entry((repo, main)).or_default();
        if v.0.len() < 20 {
            v.0.push(w);
            v.1.push(run);
        }
    }
    let median = |mut v: Vec<u64>| {
        v.sort_unstable();
        v[v.len() / 2]
    };
    Ok(by.into_iter().filter(|(_, v)| v.0.len() >= 3).map(|(k, (w, r))| (k, (median(w), median(r)))).collect())
}

/// When a spooled commit was first queued (RFC 3339), while it's in the spool (waiting or claimed).
pub fn spool_added(c: &Connection, repo: &str, sha: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT MIN(added) FROM spool WHERE repo = ?1 AND sha = ?2", rusqlite::params![repo, sha], |r| r.get(0))?)
}

/// How many spooled commits up to `upto` no worker has taken yet.
pub fn spool_unclaimed_upto(c: &Connection, upto: i64) -> Result<usize> {
    // A run put back to wait (mf-61nw) isn't one a deploy's turn waits for: it stays in mf.db
    // across the restart, and a turn that waited for it would wait out its whole delay.
    Ok(c.query_row(&format!("SELECT COUNT(*) FROM spool WHERE claimed_by IS NULL AND id <= ?1 AND {DUE}"), [upto], |r| r.get::<_, i64>(0))? as usize)
}

/// The repo of each spooled commit up to `upto` no worker has taken yet (what
/// [`spool_unclaimed_upto`] counts).
pub fn spool_unclaimed_repos_upto(c: &Connection, upto: i64) -> Result<Vec<String>> {
    let mut st = c.prepare(&format!("SELECT repo FROM spool WHERE claimed_by IS NULL AND id <= ?1 AND {DUE}"))?;
    let rows = st.query_map([upto], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Where a spooled commit stands before its run has a number (mf-4xpc): its row, whether a worker
/// has taken it, its place among the waiting rows in the order workers take them (1 = next), how
/// many wait, when it was queued, and when a put-back run may go again (unix seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct SpoolPlace {
    pub id: i64,
    pub claimed: bool,
    pub place: usize,
    pub of: usize,
    pub added: String,
    pub not_before: Option<i64>,
}

/// `repo`@`sha`'s place in the spool, if it is there (mf-4xpc).
pub fn spool_place(c: &Connection, repo: &str, sha: &str) -> Result<Option<SpoolPlace>> {
    let row: Option<(i64, Option<String>, String, Option<i64>)> = c
        .query_row("SELECT id, claimed_by, added, not_before FROM spool WHERE repo = ?1 AND sha = ?2 ORDER BY claimed_by IS NULL, id LIMIT 1", params![repo, sha], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((id, claimed_by, added, not_before)) = row else { return Ok(None) };
    let mut st = c.prepare(&format!("SELECT id FROM spool WHERE claimed_by IS NULL ORDER BY {SPOOL_ORDER}"))?;
    let ids: Vec<i64> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let place = ids.iter().position(|&i| i == id).map_or(0, |p| p + 1);
    Ok(Some(SpoolPlace { id, claimed: claimed_by.is_some(), place, of: ids.len(), added, not_before: not_before.filter(|t| *t > chrono::Utc::now().timestamp()) }))
}

/// Whether the spool holds a run of `sha` in `repo`, waiting or claimed.
pub fn spool_holds(c: &Connection, repo: &str, sha: &str) -> Result<bool> {
    Ok(c.query_row("SELECT COUNT(*) FROM spool WHERE repo = ?1 AND sha = ?2", rusqlite::params![repo, sha], |r| r.get::<_, i64>(0))? > 0)
}

/// The repos with a spooled run, claimed by a worker or still waiting: runs that may yet queue a
/// runner's job (mf-nfh).
pub fn spool_repos(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT DISTINCT repo FROM spool")?;
    let v = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

pub fn spool_waiting(c: &Connection) -> Result<Vec<Job>> {
    let mut st = c.prepare(&format!("SELECT id, repo, git_ref, sha, pushed_by, on_behalf_of, scheduled, candidate FROM spool WHERE claimed_by IS NULL ORDER BY {SPOOL_ORDER}"))?;
    let v = st.query_map([], job_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v.into_iter().map(|(_, j)| j).collect())
}

/// At a server's start: jobs a stopped server had claimed are dropped, as their runs are marked
/// interrupted (`mf ci run` queues one again). Returns how many.
/// Drop the spool's claims of every worker but `alive` (mf-chb.3): a claim by a worker that's
/// gone (stale heartbeat, or none on record) never finishes.
pub fn spool_drop_claims_but(c: &Connection, alive: &[String]) -> Result<usize> {
    let claimed: Vec<String> = {
        let mut st = c.prepare("SELECT DISTINCT claimed_by FROM spool WHERE claimed_by IS NOT NULL")?;
        st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut n = 0;
    for w in claimed.iter().filter(|w| !alive.contains(w)) {
        n += c.execute("DELETE FROM spool WHERE claimed_by = ?1", [w])?;
    }
    Ok(n)
}

/// A child box mf started and whose job has not recorded its verdict (mf-vgm, mf-hg1.4).
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnBox {
    /// The job feed's secret for its slot.
    pub secret: String,
    /// The worker that started it, so recovery knows what it belonged to.
    pub worker: String,
    /// wicket's run id of the child, as spawn's answer named it (`\'\'` while unknown).
    pub run_id: String,
    /// The name the box was spawned under (mf-hg1.3), if known.
    pub name: Option<String>,
    /// Whether its box has fetched its payload yet; rows of an older mf (NULL) count fetched.
    pub fetched: bool,
    pub repo: String,
    pub git_ref: String,
    pub sha: String,
    pub run: i64,
    pub job: String,
    pub log: String,
    pub timeout_s: i64,
    /// When its spawn was answered, unix seconds.
    pub started: i64,
    /// The box directory (the checkout and scripts it was packed from).
    pub dir: String,
    /// Its payload tarball, while the box may still fetch it.
    pub tarball: Option<String>,
    /// Where its `result` upload goes (a publish's files), if it may send one.
    pub result: Option<String>,
    /// Where its `out` upload ($MF_OUT) goes, if it may send one.
    pub out: Option<String>,
    /// Whether this is the job's own box rather than a fetch box before it.
    pub job_box: bool,
    /// The node its spawn's answer named.
    pub node: Option<String>,
    /// None for the job's first box; for its one retry, the node whose time limit the first box
    /// reached (mf-9sp4), or `''` for any other cause.
    pub retry_of: Option<String>,
}

/// Record a spawned box, replacing what an earlier spawn of the same secret left (a no-room retry
/// uses the same secret, and the run id it ends with is the one wicket will know).
pub fn spawn_box_add(c: &Connection, b: &SpawnBox) -> Result<()> {
    spawn_box_add_with_exit(c, b, None)
}

/// The box can have already posted its exit while mf was still waiting for its spawn answer.
pub(crate) fn spawn_box_add_with_exit(c: &Connection, b: &SpawnBox, exit: Option<i32>) -> Result<()> {
    c.execute(
        "INSERT INTO spawn_boxes (secret, worker, run_id, repo, git_ref, sha, run, job, log, timeout_s, started, dir, tarball, result, out, job_box, name, fetched, node, retry_of, end_exit, end_feed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
         ON CONFLICT(secret) DO UPDATE SET worker = excluded.worker, run_id = excluded.run_id, repo = excluded.repo, git_ref = excluded.git_ref, sha = excluded.sha, run = excluded.run, job = excluded.job, log = excluded.log, timeout_s = excluded.timeout_s, started = excluded.started, dir = excluded.dir, tarball = excluded.tarball, result = excluded.result, out = excluded.out, job_box = excluded.job_box, name = excluded.name, fetched = excluded.fetched, node = excluded.node, retry_of = excluded.retry_of, end_exit = excluded.end_exit, end_feed = excluded.end_feed",
        params![b.secret, b.worker, b.run_id, b.repo, b.git_ref, b.sha, b.run, b.job, b.log, b.timeout_s, b.started, b.dir, b.tarball, b.result, b.out, b.job_box, b.name, b.fetched, b.node, b.retry_of, exit, exit.map(|_| true)],
    )?;
    Ok(())
}

/// Forget a box mf has seen end (or has given up on).
pub fn spawn_box_remove(c: &Connection, secret: &str) -> Result<()> {
    c.execute("DELETE FROM spawn_boxes WHERE secret = ?1", [secret])?;
    Ok(())
}

/// Records the run wicket's children learned for a box recorded before its run was known
/// (mf-hg1.3): the row stays under the same secret, name and start.
pub fn spawn_box_set_run(c: &Connection, secret: &str, run_id: &str) -> Result<usize> {
    let n = c.execute("UPDATE spawn_boxes SET run_id = ?1 WHERE secret = ?2", params![run_id, secret])?;
    Ok(n)
}

/// Marks a box's row fetched once its payload was claimed (mf-hg1.3): done under the feed's slot
/// lock, before the payload is answered, so a restart never sees an unfetched row for a box that
/// already has the job.
pub fn spawn_box_fetched(c: &Connection, secret: &str) -> Result<()> {
    c.execute("UPDATE spawn_boxes SET fetched = 1 WHERE secret = ?1", [secret])?;
    Ok(())
}

/// Keep a proved exit on the exact attempt, not on the job (which may retry). The box's own
/// exit post takes precedence over a verdict inferred from wicket's report.
pub(crate) fn spawn_box_end(c: &Connection, secret: &str, exit: i32, node: Option<&str>, feed: bool, run_id: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE spawn_boxes SET end_exit = ?2, node = COALESCE(?3, node), end_feed = ?4, run_id = COALESCE(?5, run_id)
         WHERE secret = ?1 AND job_box = 1 AND (end_exit IS NULL OR (end_feed = 0 AND ?4 = 1))",
        params![secret, exit, node, feed, run_id],
    )?;
    Ok(())
}

/// A parked job owns a unique working directory. Once its verdict is written no generation
/// of its attempt needs to be recovered.
pub(crate) fn spawn_box_forget_ended_in(c: &Connection, dir: &Path) -> Result<()> {
    c.execute("DELETE FROM spawn_boxes WHERE dir = ?1 AND end_exit IS NOT NULL", [dir.to_string_lossy().as_ref()])?;
    Ok(())
}

pub(crate) fn spawn_box_ends(c: &Connection) -> Result<std::collections::HashMap<String, (i32, bool)>> {
    let mut st = c.prepare("SELECT secret, end_exit, end_feed FROM spawn_boxes WHERE end_exit IS NOT NULL")?;
    let ends = st.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect::<rusqlite::Result<_>>()?;
    Ok(ends)
}

fn spawn_box_row(r: &rusqlite::Row) -> rusqlite::Result<SpawnBox> {
    Ok(SpawnBox {
        secret: r.get(0)?,
        worker: r.get(1)?,
        run_id: r.get(2)?,
        repo: r.get(3)?,
        git_ref: r.get(4)?,
        sha: r.get(5)?,
        run: r.get(6)?,
        job: r.get(7)?,
        log: r.get(8)?,
        timeout_s: r.get(9)?,
        started: r.get(10)?,
        dir: r.get(11)?,
        tarball: r.get(12)?,
        result: r.get(13)?,
        out: r.get(14)?,
        job_box: r.get(15)?,
        name: r.get(16)?,
        fetched: r.get::<_, Option<i64>>(17)? != Some(0),
        node: r.get(18)?,
        retry_of: r.get(19)?,
    })
}

/// Every box on record, oldest first.
pub fn spawn_boxes(c: &Connection) -> Result<Vec<SpawnBox>> {
    let mut st = c.prepare("SELECT secret, worker, run_id, repo, git_ref, sha, run, job, log, timeout_s, started, dir, tarball, result, out, job_box, name, fetched, node, retry_of FROM spawn_boxes ORDER BY started, rowid")?;
    let v = st.query_map([], spawn_box_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// One start of a job's box (mf-pxkb): kept for mf-pg06.17's view of a job's start attempts.
#[derive(Debug, Clone, PartialEq)]
pub struct StartAttempt {
    pub repo: String,
    pub run: i64,
    pub job: String,
    /// The job attempt (`JobResult::attempt`) this box was for, when mf knew it: NULL for rows
    /// recorded before mf kept it.
    pub attempt: Option<i64>,
    /// 1 for the job's first box, counting every start (a no-room refusal, a retry) of it.
    pub seq: i64,
    /// wicket's run of the box, when its spawn named one.
    pub box_run: Option<String>,
    pub node: Option<String>,
    /// When it was over, unix seconds.
    pub at: i64,
    /// Whether its box had fetched its payload: none of the job ran if it hadn't.
    pub fetched: bool,
    /// "ended", "no-room" (refused for room: the job keeps its place in line) or "capped" (mf gave
    /// up waiting for it to start).
    pub came_to: String,
    /// How mf learned it: "message" (wicket's run_finished), "state" (wicket's answer when mf asked
    /// for its runs' state), "status" (the box's own exit), "deadline", "spawn" or "wait".
    pub learned: String,
    /// wicket's status and cause for the box's run, when it gave them.
    pub status: Option<String>,
    pub cause: Option<String>,
    /// wicket's own fields for it, as JSON (mf-pg06.17): those of its run_finished or state
    /// record (status, cause, note, exit_status, node, refused_for_room), and `room`, what a
    /// refusal for room lacked (`ci_line::words::room_detail`).
    pub fields: Option<String>,
}

/// Record a start attempt as the job's next (mf-pxkb).
pub fn start_attempt_add(c: &Connection, a: &StartAttempt) -> Result<i64> {
    let seq: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM start_attempts WHERE repo = ?1 AND run = ?2 AND job = ?3", params![a.repo, a.run, a.job], |r| r.get(0))?;
    c.execute(
        "INSERT INTO start_attempts (repo, run, job, attempt, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![a.repo, a.run, a.job, a.attempt, seq, a.box_run, a.node, a.at, a.fetched, a.came_to, a.learned, a.status, a.cause, a.fields],
    )?;
    Ok(seq)
}

/// A job's start attempts, in order (mf-pxkb): `mf ci status`, `mf ci log` and the run page show
/// them (mf-pg06.17).
pub fn start_attempts(c: &Connection, repo: &str, run: i64, job: &str) -> Result<Vec<StartAttempt>> {
    let mut st = c.prepare("SELECT repo, run, job, attempt, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields FROM start_attempts WHERE repo = ?1 AND run = ?2 AND job = ?3 ORDER BY seq")?;
    let v = st
        .query_map(params![repo, run, job], |r| {
            Ok(StartAttempt { repo: r.get(0)?, run: r.get(1)?, job: r.get(2)?, attempt: r.get(3)?, seq: r.get(4)?, box_run: r.get(5)?, node: r.get(6)?, at: r.get(7)?, fetched: r.get(8)?, came_to: r.get(9)?, learned: r.get(10)?, status: r.get(11)?, cause: r.get(12)?, fields: r.get(13)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// How a restart cut a run off, for `spool_requeue` (mf-w82b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requeue {
    /// It never had a box, and the restart came soon after it was taken: it may be what stopped
    /// the server. Counted; from the second time it goes to the back.
    Quick,
    /// It never had a box, and it had waited a while (a deploy cut its wait short, mf-8o9.2): its
    /// count starts again, and it keeps its place.
    Waited,
    /// Its box had started: REQUEUE_MAX counts that (mf-26g), not this. It keeps its place.
    Started,
}

/// A run a restart cut off goes back to waiting in its own spool row (mf-8o9.3.3): the row for its
/// exact repo/ref/SHA claimed by a worker not in `alive` is released, keeping its id (its place
/// in line) and any `--first` unless moved below. A new request waiting for the same commit
/// doesn't stand in for a held claim. True when the job now waits on that ref; false when the
/// spool has no such work and it must be added.
///
/// `how` says what counts (`requeues`) and whether it keeps its place. A run cut off soon after it
/// was taken, before its box, keeps it only the first time: kept at the front, a run that stops
/// the server would be taken first after every restart (mf-w82b, 2026-12-21: a restart loop). From
/// the second time its row goes to the back of the spool (a new id, `--first` dropped).
pub fn spool_requeue(c: &Connection, job: &Job, alive: &[String], how: Requeue) -> Result<bool> {
    let same = params![job.repo, job.git_ref, job.sha];
    let claimed: Vec<(i64, String, i64)> = {
        let mut st = c.prepare("SELECT id, claimed_by, requeues FROM spool WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3 AND claimed_by IS NOT NULL")?;
        st.query_map(same, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (id, by, requeues) in claimed {
        if alive.contains(&by) {
            continue;
        }
        match how {
            Requeue::Started => {
                c.execute("UPDATE spool SET claimed_by = NULL WHERE id = ?1", [id])?;
            }
            Requeue::Waited => {
                c.execute("UPDATE spool SET claimed_by = NULL, requeues = 0 WHERE id = ?1", [id])?;
            }
            Requeue::Quick if requeues == 0 => {
                c.execute("UPDATE spool SET claimed_by = NULL, requeues = 1 WHERE id = ?1", [id])?;
            }
            Requeue::Quick => {
                c.execute_batch("SAVEPOINT spool_back")?;
                let moved = c
                    .execute(
                        "INSERT INTO spool (repo, git_ref, sha, pushed_by, on_behalf_of, added, claimed_by, first_at, scheduled, requeues, candidate, lineage)
                         SELECT repo, git_ref, sha, pushed_by, on_behalf_of, added, NULL, NULL, scheduled, requeues + 1, candidate, COALESCE(lineage, id) FROM spool WHERE id = ?1",
                        [id],
                    )
                    .and_then(|_| c.execute("DELETE FROM spool WHERE id = ?1", [id]));
                match moved {
                    Ok(_) => c.execute_batch("RELEASE spool_back")?,
                    Err(e) => {
                        let _ = c.execute_batch("ROLLBACK TO spool_back; RELEASE spool_back");
                        return Err(e.into());
                    }
                }
            }
        }
    }
    Ok(c.query_row("SELECT COUNT(*) FROM spool WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3 AND claimed_by IS NULL", same, |r| r.get::<_, i64>(0))? > 0)
}

/// How many times restarts have put this repo/ref/SHA back in the spool (mf-w82b): the most
/// any of its rows says, 0 with none.
pub fn spool_requeues(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(MAX(requeues), 0) FROM spool WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3", params![repo, git_ref, sha], |r| r.get(0))?)
}

/// The queue candidate's ref row `id` was spooled for; None for any other run, or no such row.
pub fn spool_candidate(c: &Connection, id: i64) -> Result<Option<String>> {
    Ok(c.query_row("SELECT candidate FROM spool WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten())
}

/// The spool row of a run mf is taking over after a restart, now claimed by `me` (so recovery's
/// drop of a gone worker's claims leaves it be). None when no row waits or runs.
pub fn spool_reassign(c: &Connection, repo: &str, sha: &str, me: &str) -> Result<Option<i64>> {
    c.execute("UPDATE spool SET claimed_by = ?3 WHERE repo = ?1 AND sha = ?2 AND claimed_by IS NOT NULL", params![repo, sha, me])?;
    Ok(c.query_row("SELECT id FROM spool WHERE repo = ?1 AND sha = ?2 AND claimed_by = ?3 ORDER BY id DESC LIMIT 1", params![repo, sha, me], |r| r.get(0)).optional()?)
}

/// A CI worker's heartbeat (mf-chb.3): `now` in unix seconds, and the serve.lock holder it runs
/// inside, if any.
pub fn worker_beat(c: &Connection, id: &str, serve: Option<&str>, now: i64) -> Result<()> {
    c.execute(
        "INSERT INTO workers (id, beat, serve) VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET beat = excluded.beat, serve = excluded.serve",
        rusqlite::params![id, now, serve],
    )?;
    Ok(())
}

/// One worker on record.
#[derive(Debug, Clone, PartialEq)]
pub struct Worker {
    pub id: String,
    /// Its last heartbeat, unix seconds.
    pub beat: i64,
    /// The serve.lock holder it runs inside (None: a worker outside mf serve).
    pub serve: Option<String>,
}

/// Every worker on record.
pub fn workers(c: &Connection) -> Result<Vec<Worker>> {
    let mut st = c.prepare("SELECT id, beat, serve FROM workers ORDER BY id")?;
    let v = st.query_map([], |r| Ok(Worker { id: r.get(0)?, beat: r.get(1)?, serve: r.get(2)? }))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// Forget a worker whose leftovers were recovered.
pub fn worker_forget(c: &Connection, id: &str) -> Result<()> {
    c.execute("DELETE FROM workers WHERE id = ?1", [id])?;
    Ok(())
}

/// Hold an exclusive lock on `path` (created if need be) while `f` runs: for a read-modify-write
/// of files every process on this host shares (mf-chb.1). Released when `f` returns.
pub fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    lock.lock().with_context(|| format!("locking {}", path.display()))?;
    let r = f();
    let _ = lock.unlock();
    r
}

/// Like `with_file_lock`, but shared: any number of holders at once, and none beside a
/// `with_file_lock` of the same path.
pub fn with_shared_file_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    lock.lock_shared().with_context(|| format!("locking {}", path.display()))?;
    let r = f();
    let _ = lock.unlock();
    r
}

/// Like `with_file_lock`, but returns `None` instead of waiting when another holder has `path`:
/// for an optional off-path job (a mirror push after a merge) that must never park a thread.
pub fn try_with_file_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => {
            let r = f();
            let _ = lock.unlock();
            r.map(Some)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// The next package id, from one counter; an older packages/next-id seeds it, once.
pub fn next_package_id(c: &Connection, root: &Path) -> Result<u64> {
    let old = root.join("packages").join("next-id");
    if let Some(n) = std::fs::read_to_string(&old).ok().and_then(|s| s.trim().parse::<i64>().ok()) {
        c.execute("INSERT INTO counters (name, value) VALUES ('package', ?1) ON CONFLICT(name) DO UPDATE SET value = max(value, ?1)", [n])?;
        // Another connection may have imported it a moment ago.
        match std::fs::rename(&old, root.join("packages").join("next-id.imported")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    let n: i64 = c.query_row(
        "INSERT INTO counters (name, value) VALUES ('package', 2) ON CONFLICT(name) DO UPDATE SET value = value + 1 RETURNING value - 1",
        [],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// Add a column to a table made before it existed (a no-op once it's there).
pub fn add_column(c: &Connection, table: &str, column: &str, ty: &str) -> rusqlite::Result<()> {
    let have: bool = c.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"), [column], |r| r.get::<_, i64>(0)).map(|n| n > 0)?;
    if !have {
        match c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}")) {
            // Another process added it between the look and the add.
            Err(e) if e.to_string().contains("duplicate column") => {}
            r => r?,
        }
    }
    Ok(())
}

/// Move a commit's waiting CI to the front of the spool (mf-62g): the newest moved goes first,
/// then the rest oldest first. How many entries moved (0: none waits for it).
pub fn spool_first(c: &Connection, repo: &str, sha: &str, now: i64) -> Result<usize> {
    // Moved first, it is due now too (mf-61nw): an operator who fixed what held it needn't wait.
    Ok(c.execute("UPDATE spool SET first_at = ?1, not_before = NULL WHERE claimed_by IS NULL AND repo = ?2 AND sha = ?3", rusqlite::params![now, repo, sha])?)
}

/// A job for an outside runner (mf-chb.9): queued, claimed by a runner, then done.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RemoteJob {
    pub id: i64,
    pub profile: String,
    pub repo: String,
    pub sha: String,
    pub git_ref: String,
    pub job: String,
    pub run: i64,
    pub script: String,
    /// JSON object: the job's environment.
    pub env: String,
    pub timeout_s: i64,
    #[serde(skip)]
    pub log: String,
    pub state: String,
    pub claimed_by: Option<String>,
    pub claimed_at: Option<i64>,
    pub beat: Option<i64>,
    pub exit_code: Option<i64>,
    pub timed_out: Option<bool>,
    pub why: Option<String>,
    pub created: i64,
}

const REMOTE_COLS: &str = "id, profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, claimed_by, claimed_at, beat, exit_code, timed_out, why, created";

fn remote_row(r: &rusqlite::Row) -> rusqlite::Result<RemoteJob> {
    Ok(RemoteJob {
        id: r.get(0)?,
        profile: r.get(1)?,
        repo: r.get(2)?,
        sha: r.get(3)?,
        git_ref: r.get(4)?,
        job: r.get(5)?,
        run: r.get(6)?,
        script: r.get(7)?,
        env: r.get(8)?,
        timeout_s: r.get(9)?,
        log: r.get(10)?,
        state: r.get(11)?,
        claimed_by: r.get(12)?,
        claimed_at: r.get(13)?,
        beat: r.get(14)?,
        exit_code: r.get(15)?,
        timed_out: r.get::<_, Option<i64>>(16)?.map(|v| v != 0),
        why: r.get(17)?,
        created: r.get(18)?,
    })
}

/// Queue a job for a runner; its id.
pub fn remote_add(c: &Connection, j: &RemoteJob) -> Result<i64> {
    c.execute(
        "INSERT INTO remote_jobs (profile, repo, sha, git_ref, job, run, script, env, timeout_s, log, state, created)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', ?11)",
        rusqlite::params![j.profile, j.repo, j.sha, j.git_ref, j.job, j.run, j.script, j.env, j.timeout_s, j.log, j.created],
    )?;
    Ok(c.last_insert_rowid())
}

pub fn remote_get(c: &Connection, id: i64) -> Result<Option<RemoteJob>> {
    let mut st = c.prepare(&format!("SELECT {REMOTE_COLS} FROM remote_jobs WHERE id = ?1"))?;
    let mut rows = st.query_map([id], remote_row)?;
    Ok(rows.next().transpose()?)
}

/// The newest runner job for one job of one run, if any.
pub fn remote_for(c: &Connection, repo: &str, sha: &str, run: i64, job: &str) -> Result<Option<RemoteJob>> {
    let mut st = c.prepare(&format!("SELECT {REMOTE_COLS} FROM remote_jobs WHERE repo = ?1 AND sha = ?2 AND run = ?3 AND job = ?4 ORDER BY id DESC LIMIT 1"))?;
    let mut rows = st.query_map(rusqlite::params![repo, sha, run, job], remote_row)?;
    Ok(rows.next().transpose()?)
}

/// A runner job that doesn't gate (continue-on-error, or a schedule's): runners take it after every
/// queued gating job.
pub fn remote_set_low(c: &Connection, id: i64) -> Result<()> {
    c.execute("UPDATE remote_jobs SET low = 1 WHERE id = ?1", [id])?;
    Ok(())
}

/// Records a schedule's firing for `minute`: true the first time, so it fires once per minute
/// however many processes look.
pub fn schedule_fire(c: &Connection, repo: &str, workflow: &str, minute: &str) -> Result<bool> {
    Ok(c.execute("INSERT OR IGNORE INTO schedule_fired (repo, workflow, minute) VALUES (?1, ?2, ?3)", params![repo, workflow, minute])? == 1)
}

/// The bead a failure on main is filed as (mf-pvx.7), and whether it last failed or passed.
pub fn main_failure(c: &Connection, repo: &str, key: &str) -> Result<Option<(String, String)>> {
    match c.query_row("SELECT issue, state FROM main_failure WHERE repo = ?1 AND key = ?2", params![repo, key], |r| Ok((r.get(0)?, r.get(1)?))) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn set_main_failure(c: &Connection, repo: &str, key: &str, issue: &str, state: &str) -> Result<()> {
    c.execute("INSERT INTO main_failure (repo, key, issue, state) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(repo, key) DO UPDATE SET issue = excluded.issue, state = excluded.state", params![repo, key, issue, state])?;
    Ok(())
}

/// Records a branch event for `mf watch` (mf-83s) and returns its id. The newest 5000 are kept.
pub fn watch_event_add(c: &Connection, repo: &str, git_ref: &str, kind: &str, data: &str, at: &str) -> Result<i64> {
    c.execute("INSERT INTO watch_events (repo, git_ref, kind, data, at) VALUES (?1, ?2, ?3, ?4, ?5)", params![repo, git_ref, kind, data, at])?;
    let id = c.last_insert_rowid();
    if id % 200 == 0 {
        c.execute("DELETE FROM watch_events WHERE id <= ?1", [id - 5000])?;
    }
    crate::watch::events_changed();
    Ok(id)
}

/// One watch event row: its id, branch ref, kind, JSON data and timestamp (mf-83s).
pub type WatchEventRow = (i64, String, String, String, String);

/// `repo`'s watch events after `after`, oldest first, at most `limit`.
pub fn watch_events_after(c: &Connection, repo: &str, after: i64, limit: usize) -> Result<Vec<WatchEventRow>> {
    let mut st = c.prepare("SELECT id, git_ref, kind, data, at FROM watch_events WHERE repo = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3")?;
    let rows = st.query_map(params![repo, after, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The newest watch event's id, or 0 when there are none.
pub fn watch_last_id(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(MAX(id), 0) FROM watch_events", [], |r| r.get(0))?)
}

/// The CI state mf last wrote on a branch's issue (mf-pvx.6): `pass` or `fail:<jobs>`.
/// Registers `actor`'s subject at `provider` (one per provider; a new one replaces it).
pub fn identity_set(c: &Connection, actor: &str, provider: &str, subject: &str) -> Result<()> {
    c.execute(
        "INSERT INTO identities (actor, provider, subject, added) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(actor, provider) DO UPDATE SET subject = excluded.subject, added = excluded.added, first_use = 0",
        params![actor, provider, subject, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Records the subject `actor` first signed in with at `provider`, for its notices. A link already
/// there stays, and this one never counts as registered ([`identity_registered`]).
pub fn identity_first_use(c: &Connection, actor: &str, provider: &str, subject: &str) -> Result<()> {
    c.execute(
        "INSERT INTO identities (actor, provider, subject, added, first_use) VALUES (?1, ?2, ?3, ?4, 1) ON CONFLICT(actor, provider) DO NOTHING",
        params![actor, provider, subject, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Whether an owner registered `subject` as `actor`'s at `provider`.
pub fn identity_registered(c: &Connection, actor: &str, provider: &str, subject: &str) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM identities WHERE actor = ?1 AND provider = ?2 AND subject = ?3 AND first_use = 0)", params![actor, provider, subject], |r| r.get(0))?)
}

/// Unlinks `actor` at `provider`: whether there was a link.
pub fn identity_remove(c: &Connection, actor: &str, provider: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM identities WHERE actor = ?1 AND provider = ?2", params![actor, provider])? > 0)
}

/// A link, as `GET /api/identities` gives it.
#[derive(serde::Serialize)]
pub struct Identity {
    pub actor: String,
    pub provider: String,
    pub subject: String,
    pub added: String,
    /// Recorded at the actor's first OIDC sign-in, not registered by an owner.
    pub first_use: bool,
}

/// Every link, or `actor`'s, by actor then provider.
pub fn identities(c: &Connection, actor: Option<&str>) -> Result<Vec<Identity>> {
    let mut st = c.prepare("SELECT actor, provider, subject, added, first_use FROM identities WHERE ?1 IS NULL OR actor = ?1 ORDER BY actor, provider")?;
    let rows = st.query_map(params![actor], |r| Ok(Identity { actor: r.get(0)?, provider: r.get(1)?, subject: r.get(2)?, added: r.get(3)?, first_use: r.get(4)? }))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// `actor`'s subject at `provider`, if linked.
/// A value kept in mf.db's meta table, if set.
pub fn meta_get(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

/// Every meta value whose key starts with `prefix`.
pub fn meta_like(c: &Connection, prefix: &str) -> Result<Vec<(String, String)>> {
    let mut st = c.prepare("SELECT key, value FROM meta WHERE key LIKE ?1 || '%'")?;
    let v = st.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// Sets (or, with None, clears) a value in mf.db's meta table.
pub fn meta_set(c: &Connection, key: &str, value: Option<&str>) -> Result<()> {
    match value {
        Some(v) => c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, v])?,
        None => c.execute("DELETE FROM meta WHERE key = ?1", [key])?,
    };
    Ok(())
}

/// The merge queue entry that landed `sha12` on main: its branch, who queued it, and for whom.
pub fn queued_by(c: &Connection, repo: &str, sha12: &str) -> Result<Option<(String, String, Option<String>)>> {
    Ok(c.query_row(
        "SELECT git_ref, by, on_behalf_of FROM merge_queue WHERE repo = ?1 AND state = 'merged' AND why = ?2 ORDER BY id DESC LIMIT 1",
        params![repo, format!("merged {sha12}")],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?)
}

pub fn identity(c: &Connection, actor: &str, provider: &str) -> Result<Option<String>> {
    match c.query_row("SELECT subject FROM identities WHERE actor = ?1 AND provider = ?2", params![actor, provider], |r| r.get(0)) {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Records who pushed `git_ref` last (a push by a person or an agent, not the queue or a rerun).
pub fn set_branch_owner(c: &Connection, repo: &str, git_ref: &str, actor: &str) -> Result<()> {
    c.execute("INSERT INTO branch_owner (repo, git_ref, actor) VALUES (?1, ?2, ?3) ON CONFLICT(repo, git_ref) DO UPDATE SET actor = excluded.actor", params![repo, git_ref, actor])?;
    Ok(())
}

/// The passkey ask made for `user` over one version of a branch's protected files (a digest of
/// their paths and blob ids): its approval id and the action text it was last made for.
pub fn passkey_asked(c: &Connection, repo: &str, git_ref: &str, user: &str, digest: &str) -> Result<Option<(String, String)>> {
    c.execute("CREATE TABLE IF NOT EXISTS passkey_asked (repo TEXT NOT NULL, git_ref TEXT NOT NULL, user TEXT NOT NULL, digest TEXT NOT NULL, approval TEXT NOT NULL, action TEXT NOT NULL, PRIMARY KEY (repo, git_ref, user, digest))", [])?;
    Ok(c.query_row("SELECT approval, action FROM passkey_asked WHERE repo = ?1 AND git_ref = ?2 AND user = ?3 AND digest = ?4", params![repo, git_ref, user, digest], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

/// Whether `user` was asked about another version of the branch's protected change than `digest`
/// (mf-o17n review: an ask that replaces it is news, though the head may have been told of).
pub fn passkey_asked_other(c: &Connection, repo: &str, git_ref: &str, user: &str, digest: &str) -> Result<bool> {
    passkey_asked(c, repo, git_ref, user, digest)?;
    let n: i64 = c.query_row("SELECT COUNT(*) FROM passkey_asked WHERE repo = ?1 AND git_ref = ?2 AND user = ?3 AND digest != ?4", params![repo, git_ref, user, digest], |r| r.get(0))?;
    Ok(n > 0)
}

/// Remembers the ask for that version; only the branch's latest version is kept per user.
pub fn set_passkey_asked(c: &Connection, repo: &str, git_ref: &str, user: &str, digest: &str, approval: &str, action: &str) -> Result<()> {
    passkey_asked(c, repo, git_ref, user, digest)?;
    // The new row and the others' removal in one transaction (mf-o17n review): a failed insert or
    // delete, or mf stopping between them, leaves only the earlier version's row, so the next ask
    // that is recorded still reads as another version, and is told.
    let tx = c.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO passkey_asked (repo, git_ref, user, digest, approval, action) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(repo, git_ref, user, digest) DO UPDATE SET approval = excluded.approval, action = excluded.action",
        params![repo, git_ref, user, digest, approval, action],
    )?;
    tx.execute("DELETE FROM passkey_asked WHERE repo = ?1 AND git_ref = ?2 AND user = ?3 AND digest != ?4", params![repo, git_ref, user, digest])?;
    tx.commit()?;
    Ok(())
}

/// Records that `sha` was pushed to `git_ref` by a token that may merge (not `--no-merge`): the
/// merge queue keeps such a head queued though it is not the one that was approved (mf-14i7).
/// Only the branch's newest such heads are kept.
pub fn set_merger_head(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<()> {
    c.execute("CREATE TABLE IF NOT EXISTS merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha))", [])?;
    c.execute("DELETE FROM merger_head WHERE repo = ?1 AND git_ref = ?2 AND sha != ?3", params![repo, git_ref, sha])?;
    c.execute("INSERT OR IGNORE INTO merger_head (repo, git_ref, sha) VALUES (?1, ?2, ?3)", params![repo, git_ref, sha])?;
    Ok(())
}

/// Forgets every merger mark of `git_ref`: its head moved or it is gone, not by a token that may merge.
pub fn clear_merger_heads(c: &Connection, repo: &str, git_ref: &str) -> Result<()> {
    c.execute("CREATE TABLE IF NOT EXISTS merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha))", [])?;
    c.execute("DELETE FROM merger_head WHERE repo = ?1 AND git_ref = ?2", params![repo, git_ref])?;
    Ok(())
}

/// Forgets every merger mark of `git_ref` but the one at `keep` (mf-zz6b).
pub fn clear_merger_heads_but(c: &Connection, repo: &str, git_ref: &str, keep: &str) -> Result<()> {
    c.execute("CREATE TABLE IF NOT EXISTS merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha))", [])?;
    c.execute("DELETE FROM merger_head WHERE repo = ?1 AND git_ref = ?2 AND sha != ?3", params![repo, git_ref, keep])?;
    Ok(())
}

/// Whether `sha` was pushed to `git_ref` by a token that may merge, and is still that push's head.
pub fn merger_head(c: &Connection, repo: &str, git_ref: &str, sha: &str) -> Result<bool> {
    c.execute("CREATE TABLE IF NOT EXISTS merger_head (repo TEXT NOT NULL, git_ref TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo, git_ref, sha))", [])?;
    Ok(c.query_row("SELECT 1 FROM merger_head WHERE repo = ?1 AND git_ref = ?2 AND sha = ?3", params![repo, git_ref, sha], |_| Ok(())).optional()?.is_some())
}

/// When the verified caller last pushed `git_ref`, as mf recorded it (RFC 3339), if it did.
pub fn branch_pushed_at(c: &Connection, repo: &str, git_ref: &str) -> Result<Option<String>> {
    c.execute("CREATE TABLE IF NOT EXISTS branch_callers (repo TEXT NOT NULL, git_ref TEXT NOT NULL, role TEXT NOT NULL, principal TEXT NOT NULL, session TEXT, at TEXT NOT NULL, PRIMARY KEY (repo, git_ref, role))", [])?;
    Ok(c.query_row("SELECT at FROM branch_callers WHERE repo = ?1 AND git_ref = ?2 AND role = 'pusher' ORDER BY at DESC LIMIT 1", params![repo, git_ref], |r| r.get(0)).optional()?)
}

/// Every branch's last push in a repo: `git_ref` to when mf recorded it (RFC 3339). A single query
/// for the board's touched times.
pub fn branch_pushers(c: &Connection, repo: &str) -> Result<std::collections::HashMap<String, String>> {
    c.execute("CREATE TABLE IF NOT EXISTS branch_callers (repo TEXT NOT NULL, git_ref TEXT NOT NULL, role TEXT NOT NULL, principal TEXT NOT NULL, session TEXT, at TEXT NOT NULL, PRIMARY KEY (repo, git_ref, role))", [])?;
    let mut st = c.prepare("SELECT git_ref, at FROM branch_callers WHERE repo = ?1 AND role = 'pusher'")?;
    let rows = st.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (git_ref, at) = row?;
        out.insert(git_ref, at);
    }
    Ok(out)
}

/// Who pushed `git_ref` last.
pub fn branch_owner(c: &Connection, repo: &str, git_ref: &str) -> Result<Option<String>> {
    match c.query_row("SELECT actor FROM branch_owner WHERE repo = ?1 AND git_ref = ?2", params![repo, git_ref], |r| r.get(0)) {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A verified wicket caller recorded for a branch in a role: `pusher` (the last push), `requester`
/// (the last review request) or `reviewer` (the first verdict). The newest of a role replaces the
/// older, except a reviewer, which stays (see `keep`).
pub fn set_branch_caller(c: &Connection, repo: &str, git_ref: &str, role: &str, principal: &str, session: Option<&str>, keep: bool) -> Result<()> {
    let verb = if keep { "INSERT OR IGNORE" } else { "INSERT OR REPLACE" };
    c.execute(&format!("{verb} INTO branch_callers (repo, git_ref, role, principal, session, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"), params![repo, git_ref, role, principal, session, chrono::Utc::now().to_rfc3339()])?;
    Ok(())
}

/// The wicket caller recorded for a branch in a role: (principal, session).
pub fn branch_caller(c: &Connection, repo: &str, git_ref: &str, role: &str) -> Result<Option<(String, Option<String>)>> {
    match c.query_row("SELECT principal, session FROM branch_callers WHERE repo = ?1 AND git_ref = ?2 AND role = ?3", params![repo, git_ref, role], |r| Ok((r.get(0)?, r.get(1)?))) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Each branch's last pusher in a repo, from one query: `mf queue` uses it to pick the asker's
/// branches without asking git about every branch (mf-cv9).
pub fn branch_owners(c: &Connection, repo: &str) -> Result<std::collections::HashMap<String, String>> {
    let mut st = c.prepare("SELECT git_ref, actor FROM branch_owner WHERE repo = ?1")?;
    let rows = st.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (git_ref, actor) = row?;
        out.insert(git_ref, actor);
    }
    Ok(out)
}

/// One pending Beads notice in `issue_outbox` (mf-vz3g): a merge event (expanded once into its
/// comment and close rows), a comment, or a close whose checks are run again when it is retried.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRow {
    pub id: i64,
    pub repo: String,
    pub kind: String,
    pub key: String,
    pub issue: Option<String>,
    pub git_ref: Option<String>,
    pub sha: Option<String>,
    pub actor: Option<String>,
    pub previous_main: Option<String>,
    pub text: Option<String>,
    pub branch_named: bool,
    pub at: i64,
}

const OUTBOX_COLS: &str = "id, repo, kind, key, issue, git_ref, sha, actor, previous_main, text, branch_named, at";

fn outbox_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxRow> {
    Ok(OutboxRow {
        id: r.get(0)?,
        repo: r.get(1)?,
        kind: r.get(2)?,
        key: r.get(3)?,
        issue: r.get(4)?,
        git_ref: r.get(5)?,
        sha: r.get(6)?,
        actor: r.get(7)?,
        previous_main: r.get(8)?,
        text: r.get(9)?,
        branch_named: r.get::<_, i64>(10)? != 0,
        at: r.get(11)?,
    })
}

/// Records a merge event durably (mf-vz3g), once per issue and commit: two branches of two issues
/// can land at one commit (mf-l8hc).
#[allow(clippy::too_many_arguments)]
pub fn outbox_merge(c: &Connection, repo: &str, issue: &str, git_ref: &str, sha: &str, actor: &str, previous_main: Option<&str>, branch_named: bool, at: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO issue_outbox (repo, kind, key, issue, git_ref, sha, actor, previous_main, branch_named, at) VALUES (?1, 'merge', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![repo, format!("{issue}:{sha}"), issue, git_ref, sha, actor, previous_main, branch_named as i64, at],
    )?;
    Ok(())
}

/// Queues an issue comment; the same (repo, key) is queued once only.
pub fn outbox_comment(c: &Connection, repo: &str, key: &str, issue: &str, text: &str, sha: Option<&str>, at: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO issue_outbox (repo, kind, key, issue, sha, text, at) VALUES (?1, 'comment', ?2, ?3, ?4, ?5, ?6)",
        params![repo, key, issue, sha, text, at],
    )?;
    Ok(())
}

/// Queues a close to check again and try; the same (repo, key) is queued once only.
#[allow(clippy::too_many_arguments)]
pub fn outbox_close(c: &Connection, repo: &str, key: &str, issue: &str, reason: &str, sha: &str, branch_named: bool, at: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO issue_outbox (repo, kind, key, issue, text, sha, branch_named, at) VALUES (?1, 'close', ?2, ?3, ?4, ?5, ?6, ?7)",
        params![repo, key, issue, reason, sha, branch_named as i64, at],
    )?;
    Ok(())
}

/// Every pending row, oldest first.
pub fn outbox_rows(c: &Connection) -> Result<Vec<OutboxRow>> {
    let q = format!("SELECT {OUTBOX_COLS} FROM issue_outbox ORDER BY id");
    let mut st = c.prepare(&q)?;
    let rows = st.query_map([], outbox_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn outbox_delete(c: &Connection, id: i64) -> Result<()> {
    c.execute("DELETE FROM issue_outbox WHERE id = ?1", [id])?;
    Ok(())
}

/// Whether any outbox row is older than `cutoff`.
pub fn outbox_has_older(c: &Connection, cutoff: i64) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM issue_outbox WHERE at < ?1)", [cutoff], |r| r.get(0))?)
}

/// Drops rows older than `cutoff`, returning them in id order so each can be logged once.
pub fn outbox_expire(c: &Connection, cutoff: i64) -> Result<Vec<OutboxRow>> {
    let q = format!("SELECT {OUTBOX_COLS} FROM issue_outbox WHERE at < ?1 ORDER BY id");
    let expired: Vec<OutboxRow> = {
        let mut st = c.prepare(&q)?;
        let rows = st.query_map([cutoff], outbox_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !expired.is_empty() {
        c.execute("DELETE FROM issue_outbox WHERE at < ?1", [cutoff])?;
    }
    Ok(expired)
}

fn outbox_tx(c: &Connection, f: impl FnOnce() -> Result<()>) -> Result<()> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    match f() {
        Ok(()) => c.execute_batch("COMMIT").map_err(Into::into),
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Expands a merge row once into its merge comment and close, and removes the merge row, in one
/// transaction. The comment is inserted first so it is always delivered before the close.
#[allow(clippy::too_many_arguments)]
pub fn outbox_expand_merge(c: &Connection, merge_id: i64, repo: &str, issue: &str, sha: &str, comment_key: &str, comment: &str, close_key: &str, reason: &str, branch_named: bool, at: i64) -> Result<()> {
    outbox_tx(c, || {
        c.execute("DELETE FROM issue_outbox WHERE id = ?1", [merge_id])?;
        outbox_comment(c, repo, comment_key, issue, comment, Some(sha), at)?;
        outbox_close(c, repo, close_key, issue, reason, sha, branch_named, at)?;
        Ok(())
    })
}

/// Replaces a close row by one "left open because …" comment row, in one transaction.
pub fn outbox_left_open(c: &Connection, close_id: i64, repo: &str, issue: &str, sha: &str, text: &str, at: i64) -> Result<()> {
    outbox_tx(c, || {
        c.execute("DELETE FROM issue_outbox WHERE id = ?1", [close_id])?;
        let key = format!("leftopen:{issue}:{sha}");
        outbox_comment(c, repo, &key, issue, text, Some(sha), at)?;
        Ok(())
    })
}

pub fn issue_ci_state(c: &Connection, repo: &str, git_ref: &str) -> Result<Option<String>> {
    match c.query_row("SELECT state FROM issue_ci WHERE repo = ?1 AND git_ref = ?2", params![repo, git_ref], |r| r.get(0)) {
        Ok(s) => Ok(Some(s)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn set_issue_ci_state(c: &Connection, repo: &str, git_ref: &str, state: &str) -> Result<()> {
    c.execute("INSERT INTO issue_ci (repo, git_ref, state) VALUES (?1, ?2, ?3) ON CONFLICT(repo, git_ref) DO UPDATE SET state = excluded.state", params![repo, git_ref, state])?;
    Ok(())
}

/// The runner jobs a newer main commit's took over (mf-chb.9), by that commit's short sha: their
/// `why` ends ": <sha12> runs it" (mf-3mx: their runs wait on its).
pub fn remote_superseded_by(c: &Connection, repo: &str, by12: &str) -> Result<Vec<RemoteJob>> {
    let mut st = c.prepare(&format!("SELECT {REMOTE_COLS} FROM remote_jobs WHERE repo = ?1 AND state = 'done' AND why LIKE ?2 ORDER BY id"))?;
    let rows = st.query_map(rusqlite::params![repo, format!("%: {by12} runs it")], remote_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// The job a claim by `who` gets (one transaction: no two runners take it): the oldest queued job
/// of a profile, or one this claim already holds (mf-g9fu).
///
/// A claim's answer can be lost (a reset, a 502, mf restarting) after the job was marked claimed,
/// and its runner then never knows it has one. So a claim by `who` first gets back a job `who`
/// holds that never started (no beat, log or result from its runner): a runner claims only when it
/// runs nothing, so it never had that job. That covers a repeat of the same claim (a runner sends
/// a `claim_id` and repeats it until it has an answer) and a runner older than mf-g9fu, which sends
/// none. The job is bound to the claim's id, so a late copy of an older answer, should one reach a
/// runner, is refused at its first beat (`remote_beat`) and never runs.
///
/// A job that started is never handed out again, nor one `who` doesn't hold.
pub fn remote_claim(c: &Connection, profile: &str, who: &str, claim_id: Option<&str>, now: i64) -> Result<Option<RemoteJob>> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> Result<Option<RemoteJob>> {
        let held: Option<i64> = c
            // A beat since its claim is a start too, when a build before recorded it (a rollback
            // and back): that build's beats set no `started`.
            .query_row(
                "SELECT id FROM remote_jobs WHERE profile = ?1 AND state = 'claimed' AND claimed_by = ?2 AND started IS NULL AND beat IS claimed_at ORDER BY id LIMIT 1",
                [profile, who],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = held {
            c.execute("UPDATE remote_jobs SET claim_id = ?1, claimed_at = ?2, beat = ?2 WHERE id = ?3", rusqlite::params![claim_id, now, id])?;
            return remote_get(c, id);
        }
        let id: Option<i64> = c
            // Gating jobs first (Wicket, 2026-12-04): a continue-on-error or scheduled job waits
            // behind every queued gating one; oldest first within each.
            .query_row("SELECT id FROM remote_jobs WHERE profile = ?1 AND state = 'queued' ORDER BY low, id LIMIT 1", [profile], |r| r.get(0))
            .ok();
        let Some(id) = id else { return Ok(None) };
        c.execute("UPDATE remote_jobs SET state = 'claimed', claimed_by = ?1, claimed_at = ?2, beat = ?2, claim_id = ?3 WHERE id = ?4", rusqlite::params![who, now, claim_id, id])?;
        remote_get(c, id)
    })();
    match r {
        Ok(v) => {
            c.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// A runner's heartbeat on its claimed job (its first marks the job started); false if the job
/// isn't its, isn't running, or is held by another claim than `claim_id` (when it names one).
/// A job claimed with no id (by the build before, or a runner older than mf-g9fu) takes the id
/// of its runner's first beat that names one: mf updated while a runner, updated too, runs it.
pub fn remote_beat(c: &Connection, id: i64, who: &str, claim_id: Option<&str>, now: i64) -> Result<bool> {
    Ok(c.execute(
        "UPDATE remote_jobs SET beat = ?1, started = COALESCE(started, ?1), claim_id = COALESCE(claim_id, ?4) WHERE id = ?2 AND claimed_by = ?3 AND state = 'claimed' AND (?4 IS NULL OR claim_id IS NULL OR claim_id IS ?4)",
        rusqlite::params![now, id, who, claim_id],
    )? == 1)
}

/// A runner's fetch of `repo` (mf-g9fu): its claimed jobs of that repo reached it, so they count
/// as started. How many it marked.
pub fn remote_fetched(c: &Connection, profile: &str, who: &str, repo: &str, now: i64) -> Result<usize> {
    Ok(c.execute(
        "UPDATE remote_jobs SET started = ?1 WHERE profile = ?2 AND claimed_by = ?3 AND repo = ?4 AND state = 'claimed' AND started IS NULL",
        rusqlite::params![now, profile, who, repo],
    )?)
}

/// mf ends a claimed job whose runner went quiet or ran past its time, only if its claim is still
/// the one mf looked at (`claimed_at`, and its last `beat` when given): a job handed back to its
/// runner meanwhile (mf-g9fu) has a fresh window, and isn't ended under it. Whether it ended it.
pub fn remote_end_if(c: &Connection, id: i64, why: &str, claimed_at: Option<i64>, beat: Option<Option<i64>>) -> Result<bool> {
    Ok(c.execute(
        "UPDATE remote_jobs SET state = 'done', why = ?1 WHERE id = ?2 AND state = 'claimed' AND claimed_at IS ?3 AND (?4 = 0 OR beat IS ?5)",
        rusqlite::params![why, id, claimed_at, beat.is_some() as i64, beat.flatten()],
    )? == 1)
}

/// Whether runner job `id` is held by the claim `claim_id` (a claim that sent no id holds it too,
/// and a job claimed with none is held by any id: its runner's, as its caller checks).
pub fn remote_claim_is(c: &Connection, id: i64, claim_id: Option<&str>) -> Result<bool> {
    let Some(cid) = claim_id else { return Ok(true) };
    Ok(c.query_row("SELECT 1 FROM remote_jobs WHERE id = ?1 AND (claim_id IS NULL OR claim_id IS ?2)", rusqlite::params![id, cid], |_| Ok(())).optional()?.is_some())
}

/// When runner job `id` started (its runner's first beat or log), if it has.
#[cfg(test)]
pub fn remote_started(c: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(c.query_row("SELECT started FROM remote_jobs WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten())
}

/// A runner's result; false if the job isn't its, or is already done (ended by mf, say).
pub fn remote_finish(c: &Connection, id: i64, who: &str, exit_code: i64, timed_out: bool) -> Result<bool> {
    Ok(c.execute(
        "UPDATE remote_jobs SET state = 'done', exit_code = ?1, timed_out = ?2 WHERE id = ?3 AND claimed_by = ?4 AND state = 'claimed'",
        rusqlite::params![exit_code, timed_out as i64, id, who],
    )? == 1)
}

/// Ends the same job still waiting for a runner for an older commit of the same repo and ref
/// (mf-chb.9): a newer main commit's run covers it. How many it ended.
pub fn remote_supersede(c: &Connection, newer: &RemoteJob, newer_id: i64, why: &str) -> Result<usize> {
    Ok(c.execute(
        "UPDATE remote_jobs SET state = 'done', why = ?1 WHERE state = 'queued' AND id < ?2 AND repo = ?3 AND git_ref = ?4 AND job = ?5 AND profile = ?6 AND sha != ?7",
        rusqlite::params![why, newer_id, newer.repo, newer.git_ref, newer.job, newer.profile, newer.sha],
    )?)
}

/// mf ends a job itself (no runner took it, its runner went quiet, or it ran out of time).
pub fn remote_end(c: &Connection, id: i64, why: &str) -> Result<()> {
    c.execute("UPDATE remote_jobs SET state = 'done', why = ?1 WHERE id = ?2 AND state != 'done'", rusqlite::params![why, id])?;
    Ok(())
}

/// A package version kept from retention (mf-gah.7): who pinned it and when.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Pin {
    pub repo: String,
    pub package: String,
    pub version: String,
    pub by: String,
    pub at: String,
}

pub fn pin(c: &Connection, p: &Pin) -> Result<()> {
    c.execute(
        "INSERT INTO pins (repo, package, version, by, at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(repo, package, version) DO UPDATE SET by = excluded.by, at = excluded.at",
        rusqlite::params![p.repo, p.package, p.version, p.by, p.at],
    )?;
    Ok(())
}

/// Whether there was a pin to take away.
pub fn unpin(c: &Connection, repo: &str, package: &str, version: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM pins WHERE repo = ?1 AND package = ?2 AND version = ?3", [repo, package, version])? > 0)
}

/// A repo's pins, by package then version.
pub fn pins(c: &Connection, repo: &str) -> Result<Vec<Pin>> {
    let mut st = c.prepare("SELECT repo, package, version, by, at FROM pins WHERE repo = ?1 ORDER BY package, version")?;
    let rows = st.query_map([repo], |r| Ok(Pin { repo: r.get(0)?, package: r.get(1)?, version: r.get(2)?, by: r.get(3)?, at: r.get(4)? }))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// A version's file was fetched at `at` (unix seconds): retention keeps what is still fetched (mf-3em2).
pub fn fetched_mark(c: &Connection, repo: &str, package: &str, version: &str, at: i64) -> Result<()> {
    c.execute(
        "INSERT INTO package_fetched (repo, package, version, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo, package, version) DO UPDATE SET at = MAX(at, excluded.at)",
        params![repo, package, version, at],
    )?;
    Ok(())
}

/// When a version was last fetched (unix seconds), if ever.
pub fn fetched_at(c: &Connection, repo: &str, package: &str, version: &str) -> Result<Option<i64>> {
    Ok(c.query_row("SELECT at FROM package_fetched WHERE repo = ?1 AND package = ?2 AND version = ?3", [repo, package, version], |r| r.get(0)).optional()?)
}

/// Retention expired this version (what replaced it is `replaced_by`): a fetch of it answers 410.
pub fn expired_add(c: &Connection, repo: &str, package: &str, version: &str, at: i64, replaced_by: Option<&str>) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO package_expired (repo, package, version, at, replaced_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![repo, package, version, at, replaced_by],
    )?;
    Ok(())
}

/// Whether retention expired this version: when, and what replaced it.
pub fn expired_get(c: &Connection, repo: &str, package: &str, version: &str) -> Result<Option<(i64, Option<String>)>> {
    Ok(c.query_row("SELECT at, replaced_by FROM package_expired WHERE repo = ?1 AND package = ?2 AND version = ?3", [repo, package, version], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

/// Someone deleted this version, built from `commit`: no automatic run publishes it again.
pub fn deleted_add(c: &Connection, repo: &str, package: &str, version: &str, commit: &str) -> Result<()> {
    c.execute("INSERT OR REPLACE INTO package_deleted (repo, package, version, commit_sha) VALUES (?1, ?2, ?3, ?4)", params![repo, package, version, commit])?;
    Ok(())
}

pub fn deleted_get(c: &Connection, repo: &str, package: &str, version: &str) -> Result<bool> {
    Ok(c.query_row("SELECT 1 FROM package_deleted WHERE repo = ?1 AND package = ?2 AND version = ?3", [repo, package, version], |_| Ok(())).optional()?.is_some())
}

/// A person asked for the commit's run again: its deleted versions may be built.
pub fn deleted_forget(c: &Connection, repo: &str, commit: &str) -> Result<()> {
    c.execute("DELETE FROM package_deleted WHERE repo = ?1 AND commit_sha = ?2", [repo, commit])?;
    Ok(())
}

/// Package files (paths under MF_ROOT/packages) whose version was deleted or expired: the next
/// backup removes their copies from the store, then forgets them (mf-gah.7). The backup removes
/// only what's listed here, never "whatever isn't on disk", so a lost data root can't empty the bucket.
pub fn gone_add(c: &Connection, rels: &[String]) -> Result<()> {
    for r in rels {
        c.execute("INSERT OR IGNORE INTO package_gone (rel) VALUES (?1)", [r])?;
    }
    Ok(())
}

pub fn gone(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT rel FROM package_gone ORDER BY rel")?;
    let rows = st.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn gone_done(c: &Connection, rel: &str) -> Result<()> {
    c.execute("DELETE FROM package_gone WHERE rel = ?1", [rel])?;
    Ok(())
}

/// A store package file's size and sha256, kept once (mf-9e8.1): a published file never changes,
/// so backups read these from mf.db instead of re-hashing or downloading it.
pub fn package_hash_get(c: &Connection, key: &str) -> Result<Option<(u64, String)>> {
    Ok(c.query_row("SELECT size, sha256 FROM package_hashes WHERE key = ?1", [key], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))).optional()?)
}

pub fn package_hash_put(c: &Connection, key: &str, size: u64, sha256: &str) -> Result<()> {
    c.execute(
        "INSERT INTO package_hashes (key, size, sha256) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET size = excluded.size, sha256 = excluded.sha256",
        params![key, size as i64, sha256],
    )?;
    Ok(())
}

/// Record that `repo` holds an LFS object (mf-1l2.1): the store has it, and the repo serves it.
/// An object two repos hold is one row each, and one object in the store.
pub fn lfs_record(c: &Connection, repo: &str, oid: &str, size: u64, added: &str) -> Result<()> {
    c.execute("INSERT INTO lfs_objects (repo, oid, size, added) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(repo, oid) DO NOTHING", params![repo, oid, size as i64, added])?;
    Ok(())
}

/// The size of the LFS object `repo` holds under `oid`, or None when it holds none.
/// How many repos hold `oid`: none means the LFS store doesn't have it (mf-1l2.6).
pub fn lfs_holders(c: &Connection, oid: &str) -> Result<u64> {
    Ok(c.query_row("SELECT COUNT(*) FROM lfs_objects WHERE oid = ?1", [oid], |r| r.get::<_, i64>(0))? as u64)
}

pub fn lfs_held(c: &Connection, repo: &str, oid: &str) -> Result<Option<u64>> {
    let n: Option<i64> = c.query_row("SELECT size FROM lfs_objects WHERE repo = ?1 AND oid = ?2", params![repo, oid], |r| r.get(0)).optional()?;
    Ok(n.map(|n| n as u64))
}

/// One repo's claim on an LFS object, and when it was added and last seen referenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsObject {
    pub repo: String,
    pub oid: String,
    pub size: u64,
    pub added: String,
    pub seen: Option<String>,
}

/// Every repo's LFS claims, for a garbage collection pass (mf-1l2.6).
pub fn lfs_objects(c: &Connection) -> Result<Vec<LfsObject>> {
    let mut st = c.prepare("SELECT repo, oid, size, added, seen FROM lfs_objects ORDER BY oid, repo")?;
    let rows = st.query_map([], |r| {
        Ok(LfsObject { repo: r.get(0)?, oid: r.get(1)?, size: r.get::<_, i64>(2)? as u64, added: r.get(3)?, seen: r.get(4)? })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Say an object was referenced in this pass: every repo's row for it moves together, so the
/// grace starts from the last ref any of them reaches, not one repo's older upload.
pub fn lfs_touch(c: &Connection, oid: &str, seen: &str) -> Result<usize> {
    Ok(c.execute("UPDATE lfs_objects SET seen = ?1 WHERE oid = ?2", params![seen, oid])?)
}

/// `lfs_touch` if `repo` holds `oid`, both in one statement: whether it does.
pub fn lfs_touch_if_held(c: &Connection, repo: &str, oid: &str, seen: &str) -> Result<bool> {
    Ok(c.execute("UPDATE lfs_objects SET seen = ?1 WHERE oid = ?2 AND EXISTS (SELECT 1 FROM lfs_objects WHERE repo = ?3 AND oid = ?2)", params![seen, oid, repo])? > 0)
}

/// `lfs_touch` for a GC pass, whose `seen` is when it started: a later one, written since, stays.
pub fn lfs_touch_forward(c: &Connection, oid: &str, seen: &str) -> Result<()> {
    c.execute("UPDATE lfs_objects SET seen = ?1 WHERE oid = ?2 AND (seen IS NULL OR seen < ?1)", params![seen, oid])?;
    Ok(())
}

/// Drop every claim on `oid`, only if its records are still `want` (repo, added, seen), in one
/// transaction: true when dropped. A garbage collection pass's last look before it deletes the
/// object (mf-1l2.6): a batch or upload that marked it seen meanwhile keeps it.
#[cfg(test)]
pub fn lfs_forget_if_unchanged(c: &Connection, oid: &str, want: &[(String, String, Option<String>)]) -> Result<bool> {
    in_transaction(c, || lfs_forget_unchanged_within(c, oid, want))
}

/// `lfs_forget_if_unchanged` for a caller already holding a write transaction (`in_transaction`).
pub fn lfs_forget_unchanged_within(c: &Connection, oid: &str, want: &[(String, String, Option<String>)]) -> Result<bool> {
    let mut st = c.prepare_cached("SELECT repo, added, seen FROM lfs_objects WHERE oid = ?1 ORDER BY repo")?;
    let now: Vec<(String, String, Option<String>)> = st.query_map([oid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut want = want.to_vec();
    want.sort();
    if now != want {
        return Ok(false);
    }
    c.execute("DELETE FROM lfs_objects WHERE oid = ?1", [oid])?;
    Ok(true)
}

/// Run `f` in one write transaction, its lock taken at the start: all of its writes, or none.
pub fn in_transaction<T>(c: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    match f() {
        Ok(v) => {
            if let Err(e) = c.execute_batch("COMMIT") {
                let _ = c.execute_batch("ROLLBACK");
                return Err(e.into());
            }
            Ok(v)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Drop one repo's claim (a repo that no longer exists, mf-1l2.6).
pub fn lfs_forget_claim(c: &Connection, repo: &str, oid: &str) -> Result<()> {
    c.execute("DELETE FROM lfs_objects WHERE repo = ?1 AND oid = ?2", params![repo, oid])?;
    Ok(())
}

/// One LFS GC pass, as `mf lfs status` reports it (mf-1l2.5): when it ran, and how much it
/// removed from the store and the repo records. A dry run removes nothing and is not recorded.
/// A list-only pass (`[lfs] gc = "list"`, mf-757z) is recorded too, with its counts being what it
/// would remove and `list_only` set; a pass that did not finish has `complete` false and `error`
/// saying why. The last three columns are new and nullable/defaulted so an older mf still reads
/// and writes this table after a rollback.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LfsGc {
    pub at: String,
    pub objects: u64,
    pub chunks: u64,
    pub claims: u64,
    pub grace_days: u64,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub list_only: bool,
}

/// Record the pass that just completed (or failed), replacing the one before it: a data root
/// needs the newest.
pub fn lfs_gc_record(c: &Connection, g: &LfsGc) -> Result<()> {
    c.execute(
        "INSERT INTO lfs_gc (id, at, objects, chunks, claims, grace_days, complete, error, list_only) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET at = excluded.at, objects = excluded.objects, chunks = excluded.chunks, claims = excluded.claims, grace_days = excluded.grace_days, complete = excluded.complete, error = excluded.error, list_only = excluded.list_only",
        params![g.at, g.objects as i64, g.chunks as i64, g.claims as i64, g.grace_days as i64, g.complete as i64, g.error, g.list_only as i64],
    )?;
    Ok(())
}

/// The last LFS GC pass that ran here, or None when none has.
pub fn lfs_gc_last(c: &Connection) -> Result<Option<LfsGc>> {
    Ok(c.query_row("SELECT at, objects, chunks, claims, grace_days, complete, error, list_only FROM lfs_gc WHERE id = 1", [], |r| {
        Ok(LfsGc {
            at: r.get(0)?,
            objects: r.get::<_, i64>(1)? as u64,
            chunks: r.get::<_, i64>(2)? as u64,
            claims: r.get::<_, i64>(3)? as u64,
            grace_days: r.get::<_, i64>(4)? as u64,
            complete: r.get::<_, Option<i64>>(5)?.unwrap_or(1) != 0,
            error: r.get(6)?,
            list_only: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
        })
    })
    .optional()?)
}


/// Record a token minted over the API for `user` at `now` (unix seconds), if they've minted fewer
/// than `per_hour` in the hour before it; otherwise how many they have (mf-gah.4). Revoking a
/// token doesn't take its mint back, so the rate holds however tokens come and go.
pub fn take_mint(c: &Connection, user: &str, now: i64, per_hour: usize) -> Result<std::result::Result<(), usize>> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| -> Result<std::result::Result<(), usize>> {
        c.execute("DELETE FROM mints WHERE at <= ?1", [now - 3600])?;
        let n: i64 = c.query_row("SELECT COUNT(*) FROM mints WHERE user = ?1", [user], |r| r.get(0))?;
        if n as usize >= per_hour {
            return Ok(Err(n as usize));
        }
        c.execute("INSERT INTO mints (user, at) VALUES (?1, ?2)", rusqlite::params![user, now])?;
        Ok(Ok(()))
    })();
    match r {
        Ok(v) => {
            c.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// The next run number, from one counter (first run: 1).
pub fn next_run(c: &Connection) -> Result<u64> {
    let n: i64 = c.query_row(
        "INSERT INTO counters (name, value) VALUES ('run', 2) ON CONFLICT(name) DO UPDATE SET value = value + 1 RETURNING value - 1",
        [],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}
