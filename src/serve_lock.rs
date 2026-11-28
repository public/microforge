//! One `mf serve` per data root (mf-74s). Two servers on one root race on its
//! refs, notes and spool: a wicket update once left a second mf box running on
//! mf's kept volume beside the first. Each server holds `<root>/serve.lock`,
//! naming it and stamped with a heartbeat. A second server waits until the
//! holder's heartbeat is stale (it has gone) or refuses to start (it hasn't).
//!
//! A heartbeat, not flock: the two servers can be in different gVisor boxes
//! sharing the volume, and a lock in one box's kernel isn't seen by the other's.
//! A server that finds the file naming someone else (the holder thought it had
//! gone, and took over) exits at once rather than share the root.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const FILE: &str = "serve.lock";

#[derive(Clone, Copy)]
pub struct Timing {
    /// How often the holder rewrites its stamp.
    pub beat: Duration,
    /// A stamp older than this is a holder that has gone.
    pub stale: Duration,
}

/// mf serve's: a restart waits at most `stale` for its predecessor's stamp to age.
pub const TIMING: Timing = Timing { beat: Duration::from_secs(5), stale: Duration::from_secs(20) };

pub struct Lock {
    path: PathBuf,
    me: String,
}

/// Milliseconds since the epoch: the stamp's unit.
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// (holder, stamp) from the file, if it is one.
fn read(path: &Path) -> Option<(String, u64)> {
    let s = std::fs::read_to_string(path).ok()?;
    let mut l = s.lines();
    let who = l.next()?.trim().to_string();
    let at = l.next()?.trim().parse().ok()?;
    (!who.is_empty()).then_some((who, at))
}

fn write(path: &Path, me: &str) -> Result<()> {
    let tmp = path.with_extension(format!("lock.{}", std::process::id()));
    std::fs::write(&tmp, format!("{me}\n{}\n", now())).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Take the root: at once if no live server holds it, after its stamp goes
/// stale if its holder has stopped, or an error naming the holder if it hasn't.
pub fn acquire(root: &Path, t: Timing) -> Result<Lock> {
    let path = root.join(FILE);
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let me = format!("{}:{}:{}", host.trim(), std::process::id(), hex::encode(rand::random::<[u8; 8]>()));
    let give_up = std::time::Instant::now() + t.stale + t.beat;
    let mut said = false;
    loop {
        match read(&path) {
            Some((who, at)) if who != me && now().saturating_sub(at) < t.stale.as_millis() as u64 => {
                if std::time::Instant::now() >= give_up {
                    bail!(
                        "another mf serve holds {} ({who}, its heartbeat {} ms old): two servers on one data root race on its refs and spool. Stop it first",
                        root.display(),
                        now().saturating_sub(at)
                    );
                }
                if !said {
                    eprintln!("mf serve: {} is held by {who}; waiting up to {}s for it to go", path.display(), (t.stale + t.beat).as_secs());
                    said = true;
                }
                std::thread::sleep(t.beat.min(Duration::from_millis(500)).max(Duration::from_millis(50)));
            }
            _ => break,
        }
    }
    write(&path, &me)?;
    // Two starting at once: both wrote; the rename that landed last wins, and the other sees it.
    std::thread::sleep(t.beat.min(Duration::from_millis(250)));
    match read(&path) {
        Some((who, _)) if who == me => Ok(Lock { path, me }),
        Some((who, _)) => bail!("another mf serve ({who}) took {} as this one started", root.display()),
        None => bail!("{} went away as this mf serve started", path.display()),
    }
}

impl Lock {
    /// One heartbeat: Err when the file no longer names this server.
    pub fn beat(&self) -> Result<()> {
        match read(&self.path) {
            Some((who, _)) if who == self.me => write(&self.path, &self.me),
            Some((who, _)) => bail!("{} now names {who}, not this server", self.path.display()),
            None => bail!("{} is gone", self.path.display()),
        }
    }

    /// mf serve's heartbeat: exits the process if another server took the root.
    pub fn keep(self, t: Timing) {
        std::thread::spawn(move || loop {
            std::thread::sleep(t.beat);
            if let Err(e) = self.beat() {
                eprintln!("mf serve: {e:#}; stopping, so as not to share the data root");
                std::process::exit(1);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Timing = Timing { beat: Duration::from_millis(100), stale: Duration::from_secs(1) };

    #[test]
    fn a_fresh_root_is_taken_at_once() {
        let d = tempfile::tempdir().unwrap();
        let l = acquire(d.path(), FAST).unwrap();
        l.beat().unwrap();
    }

    #[test]
    fn a_live_holder_keeps_the_root() {
        let d = tempfile::tempdir().unwrap();
        let first = acquire(d.path(), FAST).unwrap();
        let root = d.path().to_path_buf();
        let second = std::thread::spawn(move || acquire(&root, FAST).map(|_| ()));
        // The first keeps beating while the second waits.
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            first.beat().unwrap();
        }
        let e = second.join().unwrap().unwrap_err();
        assert!(format!("{e:#}").contains("another mf serve holds"), "{e:#}");
        first.beat().unwrap();
    }

    #[test]
    fn a_gone_holder_is_waited_out_then_replaced() {
        let d = tempfile::tempdir().unwrap();
        let first = acquire(d.path(), FAST).unwrap();
        drop(first); // stops beating, as a server that has ended
        let t0 = std::time::Instant::now();
        let second = acquire(d.path(), FAST).unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(500), "took the root before the stamp was stale");
        second.beat().unwrap();
    }

    #[test]
    fn a_stale_stamp_is_taken_without_waiting_and_the_old_holder_sees_it() {
        let d = tempfile::tempdir().unwrap();
        let first = acquire(d.path(), FAST).unwrap();
        std::fs::write(d.path().join(FILE), format!("{}\n{}\n", first.me, now() - 60_000)).unwrap();
        let second = acquire(d.path(), FAST).unwrap();
        assert!(first.beat().is_err(), "the old holder must notice it no longer holds the root");
        second.beat().unwrap();
    }
}
