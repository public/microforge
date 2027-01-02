//! The reset's durable rename intent and the transaction that goes with each permutation of
//! the repositories. With the root locked, the file system can be recovered to the recorded
//! intent before this transaction runs; the row's phase says whether it already committed.
use anyhow::{Context, Result, bail};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::path::Path;

const TABLES: &[&str] = &[
    "archive_cleanup_pending", "behind_main_seen", "bisect_retests", "branch_callers", "branch_owner", "ci_finished_seen", "conflict_told",
    "github_jobs", "github_progress", "issue_ci", "job_failures", "linger_stretched", "main_failure", "merge_queue", "merge_ready_seen", "merger_head",
    "passkey_asked", "queue_failure_seen", "queue_hold", "queue_streak", "remote_jobs", "run_causes", "spawn_boxes", "spool", "start_attempts",
    "when_green", "when_green_unreadable",
];
const KEYS: &[&str] = &["main-red:", "main-green:", "main-red-run:", "main-told:", "main-followup:", "github-main:", "ci_evidence_progress:"];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Identity {
    pub id: String,
    pub old: String,
    pub tip: String,
    pub old_refs: String,
    pub report: String,
    pub frontier: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    Forward = 1,
    Reset = 2,
    Back = 3,
    Returned = 4,
}

#[derive(Debug)]
pub(super) struct Record {
    pub repo: String,
    pub what: Identity,
    pub phase: Phase,
    pub armed: bool,
}

pub(super) fn table_exists(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [name], |r| r.get(0))?)
}

fn open(root: &Path) -> Result<Connection> {
    let db = crate::store::open(root)?;
    // Ordinary forge operations use NORMAL. This journal must be durable before a rename, a
    // merge, or a job touching the GitHub repo can run, and before serving the new row set.
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

pub(super) fn init(root: &Path) -> Result<()> {
    open(root)?.execute_batch(
        "CREATE TABLE IF NOT EXISTS reset_repo (
            repo TEXT PRIMARY KEY, id TEXT NOT NULL, identity TEXT NOT NULL,
            phase INTEGER NOT NULL, armed INTEGER NOT NULL, rows BLOB
        )",
    )?;
    Ok(())
}

fn decode(repo: String, id: String, identity: String, phase: i64, armed: bool) -> Result<Record> {
    let what: Identity = serde_json::from_str(&identity).context("reading the reset identity")?;
    if id != what.id || id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        bail!("the reset record has a conflicting or invalid operation id");
    }
    let phase = match phase {
        1 => Phase::Forward,
        2 => Phase::Reset,
        3 => Phase::Back,
        4 => Phase::Returned,
        _ => bail!("unknown reset phase {phase}"),
    };
    Ok(Record { repo, what, phase, armed })
}

pub(super) fn records(root: &Path) -> Result<Vec<Record>> {
    let db = open(root)?;
    if !table_exists(&db, "reset_repo")? {
        return Ok(vec![]);
    }
    let mut st = db.prepare("SELECT repo, id, identity, phase, armed FROM reset_repo ORDER BY repo")?;
    let tuples = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    tuples.map(|t| {
        let (repo, id, identity, phase, armed) = t?;
        decode(repo, id, identity, phase, armed)
    }).collect()
}

pub(super) fn forward(root: &Path, repo: &str, what: &Identity) -> Result<()> {
    let changed = open(root)?.execute(
        "INSERT INTO reset_repo (repo, id, identity, phase, armed) VALUES (?1, ?2, ?3, ?4, 0)
         ON CONFLICT (repo) DO UPDATE SET id = excluded.id, identity = excluded.identity,
         phase = excluded.phase, armed = 0, rows = NULL WHERE phase = ?5 AND id <> excluded.id",
        params![repo, what.id, serde_json::to_string(what)?, Phase::Forward as i64, Phase::Returned as i64],
    )?;
    if changed != 1 {
        bail!("an earlier reset record is still in force");
    }
    Ok(())
}

pub(super) fn back(root: &Path, record: &Record) -> Result<()> {
    let changed = open(root)?.execute(
        "UPDATE reset_repo SET phase = ?3, armed = 0 WHERE repo = ?1 AND id = ?2 AND phase = ?4 AND armed = 1",
        params![record.repo, record.what.id, Phase::Back as i64, Phase::Reset as i64],
    )?;
    if changed != 1 {
        bail!("this reset is not armed for rollback");
    }
    Ok(())
}

/// Make rollback unavailable before the first irreversible use of the new main. A normal repo
/// has no entry; a repository in the middle of a transition must not get to this point at all.
pub(super) fn disarm(root: &Path, repo: &str) -> Result<()> {
    if !root.join(crate::store::FILE).try_exists()? {
        return Ok(());
    }
    let mut db = open(root)?;
    if !table_exists(&db, "reset_repo")? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let phase: Option<i64> = tx.query_row("SELECT phase FROM reset_repo WHERE repo = ?1", [repo], |r| r.get(0)).optional()?;
    match phase {
        None => (),
        Some(p) if p == Phase::Returned as i64 => (),
        Some(p) if p == Phase::Reset as i64 => {
            tx.execute("UPDATE reset_repo SET armed = 0 WHERE repo = ?1 AND armed = 1", [repo])?;
        }
        _ => bail!("{repo}: unresolved repository reset"),
    }
    tx.commit()?;
    Ok(())
}

// Keep both SQLite's dynamic value type and its contents. Real values are their bits rather
// than JSON numbers so infinity and negative zero survive as well.
#[derive(Deserialize, Serialize)]
enum Cell {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<Value> for Cell {
    fn from(v: Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Integer(n) => Self::Integer(n),
            Value::Real(n) => Self::Real(n.to_bits()),
            Value::Text(s) => Self::Text(s),
            Value::Blob(b) => Self::Blob(b),
        }
    }
}

impl From<Cell> for Value {
    fn from(v: Cell) -> Self {
        match v {
            Cell::Null => Self::Null,
            Cell::Integer(n) => Self::Integer(n),
            Cell::Real(n) => Self::Real(f64::from_bits(n)),
            Cell::Text(s) => Self::Text(s),
            Cell::Blob(b) => Self::Blob(b),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Rows {
    table: String,
    columns: Vec<String>,
    values: Vec<Vec<Cell>>,
}

fn saved(st: &mut rusqlite::Statement<'_>, table: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Rows> {
    let columns: Vec<_> = st.column_names().map(str::to_string).collect();
    let values = st.query_map(args, |r| (0..columns.len()).map(|i| r.get::<_, Value>(i).map(Cell::from)).collect())?.collect::<rusqlite::Result<_>>()?;
    Ok(Rows { table: table.into(), columns, values })
}

/// Deletes only the affected repository's branch/CI bookkeeping. Optionally save exactly what
/// was deleted. Grants, tokens, package/version data, pins, counters and other repos are outside
/// the scope in both directions.
fn clear(tx: &Connection, repo: &str, snapshot: bool) -> Result<Vec<Rows>> {
    let mut tables = Vec::new();
    // This table is scoped through the parent queue entry, not a repo column of its own.
    // Read and delete it before the parent rows go; restore it after the parents are back.
    let mut reviews = None;
    if table_exists(tx, "queue_review_seen")? {
        let scope = "WHERE entry IN (SELECT id FROM merge_queue WHERE repo = ?1)";
        if snapshot {
            reviews = Some(saved(&mut tx.prepare(&format!("SELECT * FROM queue_review_seen {scope}"))?, "queue_review_seen", &[&repo])?);
        }
        tx.execute(&format!("DELETE FROM queue_review_seen {scope}"), [repo])?;
    }
    for table in TABLES {
        if table_exists(tx, table)? {
            if snapshot {
                tables.push(saved(&mut tx.prepare(&format!("SELECT * FROM {table} WHERE repo = ?1"))?, table, &[&repo])?);
            }
            tx.execute(&format!("DELETE FROM {table} WHERE repo = ?1"), [repo])?;
        }
    }
    let keys: Vec<_> = KEYS.iter().map(|k| format!("{k}{repo}")).collect();
    let placeholders = vec!["?"; keys.len()].join(",");
    let where_keys = format!("WHERE key IN ({placeholders})");
    if snapshot {
        let args: Vec<_> = keys.iter().map(|k| k as &dyn rusqlite::ToSql).collect();
        tables.push(saved(&mut tx.prepare(&format!("SELECT key, value FROM meta {where_keys}"))?, "meta", &args)?);
    }
    tx.execute(&format!("DELETE FROM meta {where_keys}"), params_from_iter(keys))?;
    tables.extend(reviews);
    Ok(tables)
}

fn insert(tx: &Connection, repo: &str, rows: Rows) -> Result<()> {
    let table = rows.table.as_str();
    let scope = match table {
        "meta" => "key",
        "queue_review_seen" => "entry",
        t if TABLES.contains(&t) => "repo",
        _ => bail!("unknown table in reset snapshot: {table}"),
    };
    let st = tx.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?;
    if st.column_names().ne(rows.columns.iter().map(String::as_str)) {
        bail!("the schema of {table} changed since the reset");
    }
    let index = rows.columns.iter().position(|c| c == scope).context("reset snapshot has no scope column")?;
    let keys: Vec<_> = KEYS.iter().map(|k| format!("{k}{repo}")).collect();
    let placeholders = vec!["?"; rows.columns.len()].join(",");
    let mut put = tx.prepare(&format!("INSERT INTO {table} VALUES ({placeholders})"))?;
    for row in rows.values {
        let scoped = match (scope, row.get(index)) {
            ("key", Some(Cell::Text(key))) => keys.contains(key),
            ("repo", Some(Cell::Text(name))) => name == repo,
            ("entry", Some(Cell::Integer(id))) => tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM merge_queue WHERE id = ?1 AND repo = ?2)", params![id, repo], |r| r.get(0),
            )?,
            _ => false,
        };
        if !scoped {
            bail!("a reset snapshot row is outside the scope of {repo}");
        }
        put.execute(params_from_iter(row.into_iter().map(Value::from)))?;
    }
    Ok(())
}

fn restore(tx: &Connection, repo: &str, snapshot: Option<Vec<u8>>) -> Result<()> {
    let rows: Vec<Rows> = serde_json::from_slice(&snapshot.context("no row snapshot for this rollback")?)?;
    clear(tx, repo, false)?;
    for table in rows {
        insert(tx, repo, table)?;
    }
    Ok(())
}

/// Under the root lock, try the exact rollback transaction before publishing rename intent.
/// This also checks constraints and collisions, not just the saved column names.
pub(super) fn check_back(root: &Path, record: &Record) -> Result<()> {
    let mut db = open(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let snapshot = tx.query_row(
        "SELECT rows FROM reset_repo WHERE repo = ?1 AND id = ?2 AND phase = ?3 AND armed = 1",
        params![record.repo, record.what.id, Phase::Reset as i64], |r| r.get(0),
    )?;
    restore(&tx, &record.repo, snapshot)?;
    tx.rollback()?;
    Ok(())
}

/// Apply the database half exactly once, in the same transaction as its completion marker.
/// Called only after both repository identities have been placed and checked under the root lock.
pub(super) fn finish(root: &Path, record: &Record) -> Result<()> {
    let mut db = open(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (phase, snapshot): (i64, Option<Vec<u8>>) = tx.query_row(
        "SELECT phase, rows FROM reset_repo WHERE repo = ?1 AND id = ?2", params![record.repo, record.what.id], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match record.phase {
        Phase::Forward if phase == Phase::Reset as i64 => (),
        Phase::Back if phase == Phase::Returned as i64 => (),
        Phase::Forward if phase == Phase::Forward as i64 && snapshot.is_none() => {
            let rows = clear(&tx, &record.repo, true)?;
            tx.execute("UPDATE reset_repo SET phase = ?2, armed = 1, rows = ?3 WHERE repo = ?1", params![record.repo, Phase::Reset as i64, serde_json::to_vec(&rows)?])?;
        }
        Phase::Back if phase == Phase::Back as i64 => {
            restore(&tx, &record.repo, snapshot)?;
            tx.execute("UPDATE reset_repo SET phase = ?2, rows = NULL WHERE repo = ?1", params![record.repo, Phase::Returned as i64])?;
        }
        _ => bail!("reset phase or row snapshot disagrees with the recorded intent"),
    }
    tx.commit()?;
    Ok(())
}
