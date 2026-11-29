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
use rusqlite::{Connection, params};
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
    c.pragma_update(None, "journal_mode", "WAL")?;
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
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    import_users_toml(&c, root)?;
    Ok(c)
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
        "INSERT INTO tokens (sha256, user, role, agent, repos, expires, created, read_only) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            t.sha256,
            t.user,
            t.role.to_string(),
            t.agent,
            t.repos.as_ref().map(|r| serde_json::to_string(r).unwrap()),
            t.expires,
            t.created,
            t.read_only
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
    })
}

const COLS: &str = "sha256, user, role, agent, repos, expires, created, read_only";

/// Every token, oldest first.
pub fn tokens(c: &Connection) -> Result<Vec<TokenEntry>> {
    let mut st = c.prepare(&format!("SELECT {COLS} FROM tokens ORDER BY created, rowid"))?;
    let v = st.query_map([], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

pub fn add(c: &Connection, t: &TokenEntry) -> Result<()> {
    insert(c, t)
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
    tx.commit()?;
    Ok(gone)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NewToken, Root};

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
}
