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

/// Whether serve.lock names another server than the one `me` is: this one stalled past `stale` and
/// was overtaken (mf-6k3t). A lock that can't be read says nothing.
fn taken_from(root: &Path, me: Option<&str>) -> bool {
    me.is_some_and(|me| read(&root.join(FILE)).is_some_and(|(who, _)| who != me))
}

/// Whether another server has taken the root from this process.
pub fn overtaken(root: &Path) -> bool {
    taken_from(root, holder())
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
/// A stamp ahead of this clock (written while a clock was wrong) is no sign of
/// life by itself: a live holder rewrites it, so one unchanged for `stale` while
/// this one watched has gone (mf-dbo7).
pub fn acquire(root: &Path, t: Timing) -> Result<Lock> {
    let path = root.join(FILE);
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let me = format!("{}:{}:{}", host.trim(), std::process::id(), hex::encode(rand::random::<[u8; 8]>()));
    let give_up = std::time::Instant::now() + t.stale + t.beat;
    let mut said = false;
    // The stamp last read, and since when it has read so.
    let mut seen: Option<(String, u64, std::time::Instant)> = None;
    loop {
        match read(&path) {
            Some((who, at)) if who != me && now().saturating_sub(at) < t.stale.as_millis() as u64 => {
                if seen.as_ref().is_none_or(|(w, a, _)| (w, *a) != (&who, at)) {
                    seen = Some((who.clone(), at, std::time::Instant::now()));
                }
                if at > now() && seen.as_ref().is_some_and(|(_, _, since)| since.elapsed() >= t.stale) {
                    break;
                }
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

/// Refuse to open the root's mf.db from outside the box of the mf serve that holds it live
/// (mf-axpi). mf serve runs under gVisor, whose file locks the host never sees: a host process
/// opening mf.db (even read-only) finds it unlocked, resets mf.db-shm under the running server,
/// and mf dies with SIGBUS (twice on 23 Dec). Reads only serve.lock, never mf.db. A live holder
/// (its stamp fresher than `t.stale`) is no danger when it names this machine's hostname and either
/// a process here running `mf serve` (inside mf's box, as its backups are: mf serve itself) or no
/// process at all (a server here that has just stopped, its stamp not yet aged). On the host, or
/// in another box, the hostname differs (a gVisor box has its own); a live pid here that isn't
/// `mf serve` is refused too.
pub fn refuse_outside_reader(root: &Path, t: Timing) -> Result<()> {
    let Some((who, at)) = read(&root.join(FILE)) else { return Ok(()) };
    let age = now().saturating_sub(at);
    if age >= t.stale.as_millis() as u64 || holder_is_here(&who) {
        return Ok(());
    }
    bail!(
        "mf serve ({who}, its heartbeat {age} ms old) is running on {} from another box or machine: opening its mf.db from here would reset mf.db-shm under it (gVisor's file locks aren't seen outside its box) and crash it with SIGBUS. Run this inside mf's box, or stop mf first (docs/incidents/2026-12-23-host-reader-sigbus.md)",
        root.display()
    )
}

/// Whether serve.lock's holder (`host:pid:nonce`) is of this machine (or box), and is mf serve
/// running here or no process any more.
fn holder_is_here(who: &str) -> bool {
    let mut parts = who.split(':');
    let (Some(host), Some(pid)) = (parts.next(), parts.next()) else { return false };
    let here = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    if host != here.trim() || pid.parse::<u32>().is_err() {
        return false;
    }
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(c) => c.split(|b| *b == 0).any(|a| a == b"serve"),
        Err(_) => !Path::new(&format!("/proc/{pid}")).exists(),
    }
}

impl Lock {
    /// Gives the root up, for a step that held it only while it ran: a server starting next need
    /// not wait for the stamp to age.
    pub fn release(self) {
        if read(&self.path).is_some_and(|(who, _)| who == self.me) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// One heartbeat: Err when the file no longer names this server.
    pub fn beat(&self) -> Result<()> {
        match read(&self.path) {
            Some((who, _)) if who == self.me => write(&self.path, &self.me),
            Some((who, _)) => bail!("{} now names {who}, not this server", self.path.display()),
            None => bail!("{} is gone", self.path.display()),
        }
    }

    /// Hold and beat the same lock for a bounded offline operation. On lock loss, stop before
    /// continuing to write alongside its new holder. Do not set the process-wide serve leader.
    pub fn while_held<T>(self, t: Timing, work: impl FnOnce() -> T) -> T {
        let result = std::thread::scope(|scope| {
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            let lock = &self;
            scope.spawn(move || {
                while matches!(stopped.recv_timeout(t.beat), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                    if let Err(e) = lock.beat() {
                        eprintln!("mf: {e:#}; stopping, so as not to share the data root");
                        std::process::exit(1);
                    }
                }
            });
            let result = work();
            drop(stop);
            result
        });
        self.release();
        result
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
    fn a_root_is_taken_only_from_a_holder_the_lock_no_longer_names() {
        let d = tempfile::tempdir().unwrap();
        assert!(!taken_from(d.path(), Some("a:1:x")), "no lock says nothing");
        std::fs::write(d.path().join(FILE), "a:1:x\n5\n").unwrap();
        assert!(!taken_from(d.path(), Some("a:1:x")));
        assert!(taken_from(d.path(), Some("a:2:y")));
        assert!(!taken_from(d.path(), None), "a process that holds nothing has nothing taken");
        std::fs::write(d.path().join(FILE), "garbled").unwrap();
        assert!(!taken_from(d.path(), Some("a:2:y")));
    }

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
            ("issues.rs", include_str!("issues.rs")),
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
    fn a_snapshot_is_refused_from_outside_a_live_mf_serves_box() {
        // mf-axpi: a host `sqlite3 -readonly mf.db` reset mf.db-shm under mf in its gVisor box, and
        // mf died with SIGBUS. `mf db snapshot` reads serve.lock first and refuses then.
        let d = tempfile::tempdir().unwrap();
        let lock = d.path().join(FILE);
        let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        let host = host.trim();
        assert!(refuse_outside_reader(d.path(), FAST).is_ok(), "no serve.lock: no mf serve");
        // Another machine's (or box's) live mf serve.
        std::fs::write(&lock, format!("{host}-elsewhere:1:ab\n{}\n", now())).unwrap();
        let e = refuse_outside_reader(d.path(), FAST).unwrap_err().to_string();
        assert!(e.contains("SIGBUS") && e.contains("another box"), "{e}");
        // This hostname, but the pid isn't mf serve here (the host's pid 1, say): refused too.
        std::fs::write(&lock, format!("{host}:{}:ab\n{}\n", std::process::id(), now())).unwrap();
        assert!(refuse_outside_reader(d.path(), FAST).is_err(), "a pid here that isn't mf serve");
        // A process here running `mf serve`: inside mf's own box, as its backups are. Its argv must
        // keep "serve" while it is looked at: dash (GitHub's /bin/sh, mf-200p) execs the last command
        // of `sh -c 'sleep 30'` in place, and the process became `sleep 30`. The `; exit 0` keeps the
        // shell itself running, its argv `sh -c ... mf serve`. Its output goes nowhere and it is
        // its own process group, killed whole, so its `sleep` neither holds the test's output open
        // nor outlives it (nextest's LEAK).
        use std::os::unix::process::CommandExt;
        let mut serve = std::process::Command::new("sh")
            .args(["-c", "sleep 30; exit 0", "mf", "serve"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        // Its cmdline is empty until the child has exec'd sh (GitHub run 51569813218 read it in that
        // moment): wait for it, at most 10 s.
        let t0 = std::time::Instant::now();
        let argv = loop {
            let argv = std::fs::read(format!("/proc/{}/cmdline", serve.id())).unwrap_or_default();
            if !argv.is_empty() || t0.elapsed() > Duration::from_secs(10) {
                break argv;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let kill_group = |serve: &mut std::process::Child| {
            let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{}", serve.id())]).status();
            serve.wait().ok();
        };
        if !argv.split(|b| *b == 0).any(|a| a == b"serve") {
            kill_group(&mut serve);
            panic!("the stand-in's argv names serve: {:?}", String::from_utf8_lossy(&argv));
        }
        std::fs::write(&lock, format!("{host}:{}:ab\n{}\n", serve.id(), now())).unwrap();
        let here = refuse_outside_reader(d.path(), FAST);
        kill_group(&mut serve);
        assert!(here.is_ok(), "mf serve's own box: {here:?}");
        // That server has stopped, its stamp still fresh: no process here to crash.
        assert!(refuse_outside_reader(d.path(), FAST).is_ok(), "a server here that has stopped");
        // A stamp ahead of this clock may be a live server's: in doubt, refused (mf-dbo7).
        std::fs::write(&lock, format!("{host}-elsewhere:1:ab\n{}\n", weeks_ahead())).unwrap();
        assert!(refuse_outside_reader(d.path(), FAST).is_err(), "a stamp from the future");
        // A stale stamp is an mf serve that has gone: nothing to crash.
        std::fs::write(&lock, format!("{host}-elsewhere:1:ab\n{}\n", now() - 2 * FAST.stale.as_millis() as u64)).unwrap();
        assert!(refuse_outside_reader(d.path(), FAST).is_ok(), "a stale holder");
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

    /// A stamp weeks ahead, as a server on a wrong clock left it (mf-dbo7).
    fn weeks_ahead() -> u64 {
        now() + 27 * 86400 * 1000
    }

    #[test]
    fn a_stamp_from_the_future_that_stays_unchanged_is_waited_out() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(FILE), format!("gone:1:ab\n{}\n", weeks_ahead())).unwrap();
        let t0 = std::time::Instant::now();
        acquire(d.path(), FAST).unwrap().beat().unwrap();
        assert!(t0.elapsed() >= FAST.stale, "not before it was seen unchanged for the stale time");
    }

    #[test]
    fn a_holder_stamping_from_the_future_keeps_the_root_while_its_stamp_changes() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(FILE);
        let at = weeks_ahead();
        std::fs::write(&path, format!("ahead:1:ab\n{at}\n")).unwrap();
        let (stop, stopped) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let mut n = 0;
            while stopped.try_recv().is_err() {
                n += 1;
                let tmp = path.with_extension("holder");
                std::fs::write(&tmp, format!("ahead:1:ab\n{}\n", at + n)).unwrap();
                std::fs::rename(&tmp, &path).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let e = acquire(d.path(), LIVE).map(|_| ()).unwrap_err();
        stop.send(()).unwrap();
        holder.join().unwrap();
        assert!(format!("{e:#}").contains("another mf serve holds"), "{e:#}");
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
