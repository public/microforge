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

/// Whether this process leads its data root: it holds serve.lock and keeps it fresh (mf-chb.5).
static LEADER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process's serve.lock identity, once it keeps the lock.
static HOLDER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The serve.lock identity this process holds, if it holds it.
pub fn holder() -> Option<&'static str> {
    HOLDER.get().map(String::as_str)
}

/// Whether this process is the data root's leader. Today that's the one mf serve holding
/// serve.lock; a second server or a worker-only process never is.
pub fn is_leader() -> bool {
    LEADER.load(std::sync::atomic::Ordering::SeqCst)
}

/// Run `f` only in the leader: the one place every once-per-root loop goes through (the merge
/// queue, backups, gc, retention, CI's startup recovery). Whether it ran.
pub fn as_leader(f: impl FnOnce()) -> bool {
    if is_leader() {
        f();
        true
    } else {
        false
    }
}

#[derive(Clone, Copy)]
pub struct Timing {
    /// How often the holder rewrites its stamp.
    pub beat: Duration,
    /// A stamp older than this is a holder that has gone.
    pub stale: Duration,
}

/// mf serve's: a restart waits at most `stale` for its predecessor's stamp to age.
pub const TIMING: Timing = Timing { beat: Duration::from_secs(5), stale: Duration::from_secs(20) };

/// mf serve's timing, or with MF_TEST_LOCK_STALE_MS set, that `stale` and a beat a sixth of it.
/// The test suite sets it (the repo's .cargo/config.toml): each restart test waited up to 25 s for
/// the killed server's stamp to age (mf-d74). Production never sets it.
pub fn timing() -> Timing {
    match std::env::var("MF_TEST_LOCK_STALE_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        Some(ms) => Timing { beat: Duration::from_millis(ms / 6), stale: Duration::from_millis(ms) },
        None => TIMING,
    }
}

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
        let _ = HOLDER.set(self.me.clone());
        LEADER.store(true, std::sync::atomic::Ordering::SeqCst);
        std::thread::spawn(move || loop {
            std::thread::sleep(t.beat);
            if let Err(e) = self.beat() {
                LEADER.store(false, std::sync::atomic::Ordering::SeqCst);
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
    /// The live-holder test's timing: a waiter that outlasts a holder renewal by a lot, with the
    /// holder beating in step with the waiter rather than for a fixed 20 x 100 ms (mf-dhs).
    const LIVE: Timing = Timing { beat: Duration::from_millis(10), stale: Duration::from_secs(3) };

    /// A process that never kept serve.lock (a second server, a worker-only process, this test)
    /// runs none of the once-per-root loops: each goes through as_leader (mf-chb.5).
    #[test]
    fn a_process_that_isnt_leader_runs_no_singleton_loop() {
        assert!(!is_leader());
        let mut ran = false;
        assert!(!as_leader(|| ran = true));
        assert!(!ran);
        for (file, src) in [
            ("merge_queue.rs", include_str!("merge_queue.rs")),
            ("backup.rs", include_str!("backup.rs")),
            ("mirror.rs", include_str!("mirror.rs")),
            ("scrub.rs", include_str!("scrub.rs")),
            ("maintenance.rs", include_str!("maintenance.rs")),
            ("retention.rs", include_str!("retention.rs")),
            ("ci.rs", include_str!("ci.rs")),
        ] {
            assert!(src.contains("crate::serve_lock::as_leader("), "{file}'s singleton loop doesn't go through as_leader");
        }
    }

    /// Every process-wide static that holds state in mf's own code (outside tests) is in
    /// DESIGN.md's table of what one process may assume, with why (mf-chb.7).
    #[test]
    fn every_process_wide_static_is_listed_in_design() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let design = std::fs::read_to_string(root.join("DESIGN.md")).unwrap();
        let mut found = vec![];
        for e in std::fs::read_dir(root.join("src")).unwrap().flatten() {
            let file = e.file_name().to_string_lossy().to_string();
            if !file.ends_with(".rs") {
                continue;
            }
            let text = std::fs::read_to_string(e.path()).unwrap();
            // Skip test modules: from `#[cfg(test)]` before a `mod` to its closing brace.
            let (mut in_test, mut prev_cfg) = (false, false);
            for line in text.lines() {
                if in_test {
                    in_test = line != "}";
                    continue;
                }
                if prev_cfg && line.starts_with("mod ") {
                    in_test = true;
                    continue;
                }
                prev_cfg = line.starts_with("#[cfg(test)]");
                let l = line.trim_start();
                let Some(rest) = l.strip_prefix("static ").or_else(|| l.strip_prefix("pub static ")).or_else(|| l.strip_prefix("pub(crate) static ")) else { continue };
                let Some((name, ty)) = rest.split_once(':') else { continue };
                if ["Mutex", "OnceLock", "RwLock", "Condvar", "Atomic", "LazyLock"].iter().any(|t| ty.contains(t)) {
                    found.push((file.clone(), name.trim().to_string()));
                }
            }
        }
        assert!(found.len() >= 10, "the scan found too little: {found:?}");
        let unlisted: Vec<String> = found
            .iter()
            .filter(|(f, n)| !design.lines().any(|l| l.starts_with('|') && l.contains(&format!("`{f}`")) && l.contains(&format!("`{n}`"))))
            .map(|(f, n)| format!("{f} {n}"))
            .collect();
        assert!(unlisted.is_empty(), "process-wide state DESIGN.md's one-process table doesn't name: {unlisted:?}");
    }

    #[test]
    fn a_fresh_root_is_taken_at_once() {
        let d = tempfile::tempdir().unwrap();
        let l = acquire(d.path(), FAST).unwrap();
        l.beat().unwrap();
    }

    #[test]
    fn a_live_holder_keeps_the_root() {
        let d = tempfile::tempdir().unwrap();
        let first = acquire(d.path(), LIVE).unwrap();
        let root = d.path().to_path_buf();
        // Keep the first beating until the second has finished waiting: the test waits on that
        // event, not on a fixed sleep that has to outlast the stale window (mf-dhs, 2026-12-11:
        // under load a renewal came late, the second took the root, and this failed once).
        let (stop, stopped) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            while stopped.try_recv().is_err() {
                first.beat().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let second = std::thread::spawn(move || acquire(&root, LIVE).map(|_| ()));
        let e = second.join().unwrap().unwrap_err();
        stop.send(()).unwrap();
        holder.join().unwrap();
        assert!(format!("{e:#}").contains("another mf serve holds"), "{e:#}");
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
