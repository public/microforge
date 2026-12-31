//! A GitHub job's `$MF_OUT` (mf-x4dd). The wrapper packs it as a home box does and uploads that
//! one tar as the run's artifact; the GitHub box fetches it, takes the tar out of GitHub's zip and
//! sends it to mf's feed, where mf reads it as it reads a home box's.
//!
//! All of it is data from the job's own code, which can upload what it likes in its own run, this
//! artifact's name included. That is no more than writing into its own `$MF_OUT`. Fetching and
//! unpacking never changes the verdict; a good tar is read before judging as a home job's is (its
//! JUnit report can feed quarantine on main, mf-v7q1), and whatever goes wrong is a line in the
//! job's log.

use super::*;
use std::fs::File;
use std::io::{Seek, SeekFrom};

/// The artifact's name, before `-<run attempt>`, as the wrapper gives it.
pub const ARTIFACT: &str = "mf-out";
/// The one file in it, as the wrapper names it.
pub const ENTRY: &str = "mf-out.tar";
/// The tar's name in the GitHub box's directory ($MF_BOX, on its disk, not /tmp's memory).
pub const BOX_TAR: &str = "out.tar";
/// The most the box spends on fetching it.
pub const FETCH_LIMIT: Duration = Duration::from_secs(3 * 60);
/// What the box keeps of its own time after fetching, to send the tar and its result (mf-uz8b):
/// run.sh sends out.tar first (3 tries of up to 60s, 2 relinks of at most 5s, sleeps 1+2) then
/// result.json (6 tries of up to 30s, 5 relinks of at most 5s, sleeps 1..5): 413s worst case,
/// under 8 minutes.
pub const AFTER_FETCH: Duration = Duration::from_secs(8 * 60);
/// The most central directory headers a zip may hold: ours has one. Counted before the zip is
/// parsed, as parsing keeps every entry in memory.
const HEADERS_MAX: usize = 1000;

/// What the box did about the artifact, in its result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OutSaid {
    /// Its tar, of this many bytes, is in the box, to be sent to mf.
    Got(u64),
    /// There was one, or there may have been, and none of it is kept: why.
    Dropped(String),
}

/// Fetches run `id`'s artifact into `dir`/[`BOX_TAR`], within `limit`. None: the run has none (a
/// wrapper without the upload, or a job that got nowhere), said in one line.
pub fn fetch(gh: &dyn Github, id: u64, dir: &Path, limit: Duration, pause: Duration, say: &dyn Fn(&str)) -> Option<OutSaid> {
    if limit < Duration::from_secs(5) {
        return Some(dropped("the GitHub box has no time left to fetch it"));
    }
    let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch_into(gh, id, dir, Instant::now() + limit, pause)));
    let _ = std::fs::remove_file(dir.join("out.zip"));
    let why = match got {
        Ok(Ok(Some(n))) => return Some(OutSaid::Got(n)),
        Ok(Ok(None)) => {
            say("microforge: $MF_OUT: the GitHub run left no artifact of it\n");
            return None;
        }
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "reading GitHub's artifact panicked".into(),
    };
    let _ = std::fs::remove_file(dir.join(BOX_TAR));
    Some(dropped(&why))
}

fn dropped(why: &str) -> OutSaid {
    OutSaid::Dropped(why.chars().take(500).collect())
}

/// `f`, asked once more after `pause` if it fails, within `deadline`: each call gets only the
/// time that is left, and no retry is made (or slept for) once the deadline would pass.
fn twice<T>(deadline: Instant, pause: Duration, f: impl Fn(Duration) -> Result<T>) -> Result<T> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        bail!("it took too long");
    }
    match f(left) {
        Ok(v) => Ok(v),
        Err(e) => {
            let left = deadline.saturating_duration_since(Instant::now());
            if left <= pause {
                return Err(e);
            }
            std::thread::sleep(pause);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("it took too long");
            }
            f(left)
        }
    }
}

fn fetch_into(gh: &dyn Github, id: u64, dir: &Path, deadline: Instant, pause: Duration) -> Result<Option<u64>> {
    let attempt = twice(deadline, pause, |limit| gh.run(id, limit)).context("asking for the run")?.run_attempt;
    let name = format!("{ARTIFACT}-{attempt}");
    let listed = twice(deadline, pause, |limit| gh.artifacts(id, &name, limit)).context("listing its artifacts")?;
    let Some(artifact) = pick(&listed, id, &name)? else { return Ok(None) };
    let cap = crate::ci_spawn::OUT_TAR_MAX;
    let zip = dir.join("out.zip");
    let left = deadline.saturating_duration_since(Instant::now());
    let body = gh.artifact_zip(artifact, left).context("downloading it")?;
    copy_capped(body, &mut File::create(&zip)?, cap, deadline).context("downloading it")?;
    unzip_one(&zip, &dir.join(BOX_TAR), cap, deadline).map(Some)
}

/// The id of the run's one artifact called `name`, from GitHub's list of them.
fn pick(listed: &serde_json::Value, run: u64, name: &str) -> Result<Option<u64>> {
    let all = listed["artifacts"].as_array().context("GitHub's list of artifacts has no artifacts")?;
    if all.is_empty() && listed["total_count"].as_u64() == Some(0) {
        return Ok(None);
    }
    let [a] = all.as_slice() else { bail!("GitHub lists {} artifacts called {name}, not one", all.len()) };
    if listed["total_count"].as_u64() != Some(1) || a["name"].as_str() != Some(name) || a["workflow_run"]["id"].as_u64() != Some(run) {
        bail!("GitHub's list is not the one artifact {name} of run {run}");
    }
    let size = a["size_in_bytes"].as_u64().context("GitHub gives no size of the artifact")?;
    if size > crate::ci_spawn::OUT_TAR_MAX {
        bail!("{}", too_big());
    }
    a["id"].as_u64().context("GitHub gives no id of the artifact").map(Some)
}

fn too_big() -> String {
    format!("more than {} MiB", crate::ci_spawn::OUT_MAX_BYTES >> 20)
}

/// Copies at most `cap` bytes: more, or past `deadline`, is an error.
fn copy_capped(mut from: impl Read, to: &mut File, cap: u64, deadline: Instant) -> Result<u64> {
    let mut buf = vec![0; 64 << 10];
    let mut n = 0u64;
    loop {
        if Instant::now() > deadline {
            bail!("it took too long");
        }
        let got = from.read(&mut buf)?;
        if got == 0 {
            return Ok(n);
        }
        n += got as u64;
        if n > cap {
            bail!("{}", too_big());
        }
        to.write_all(&buf[..got])?;
    }
}

/// How many times a central directory header's signature is in `f`, up to past [`HEADERS_MAX`].
fn headers(f: &mut File) -> Result<usize> {
    const SIGNATURE: &[u8] = b"PK\x01\x02";
    let mut buf = vec![0; 64 << 10];
    let (mut kept, mut n) = (0, 0);
    loop {
        let got = f.read(&mut buf[kept..])?;
        if got == 0 {
            return Ok(n);
        }
        let end = kept + got;
        n += buf[..end].windows(SIGNATURE.len()).filter(|w| *w == SIGNATURE).count();
        if n > HEADERS_MAX {
            return Ok(n);
        }
        // A signature across two reads: its first bytes are looked at again with the next.
        kept = end.min(SIGNATURE.len() - 1);
        buf.copy_within(end - kept..end, 0);
    }
}

/// The zip's one entry, a plain file called [`ENTRY`], into `to`: at most `cap` bytes of it.
fn unzip_one(zip: &Path, to: &Path, cap: u64, deadline: Instant) -> Result<u64> {
    let mut f = File::open(zip)?;
    if headers(&mut f)? > HEADERS_MAX {
        bail!("its zip lists too many files");
    }
    f.seek(SeekFrom::Start(0))?;
    let mut z = zip::ZipArchive::new(f).context("its zip doesn't read")?;
    if z.len() != 1 {
        bail!("its zip holds {} entries, not one", z.len());
    }
    let entry = z.by_index(0).context("its zip doesn't read")?;
    // The type bits, where the zip has them: none, or a plain file's.
    let kind = entry.unix_mode().map_or(0, |m| m & 0o170000);
    if !matches!(entry.name(), Ok(ref n) if n == ENTRY) || !entry.is_file() || !matches!(kind, 0 | 0o100000) {
        bail!("its zip holds something other than the file {ENTRY}");
    }
    let size = entry.size();
    if size > cap {
        bail!("{}", too_big());
    }
    let n = copy_capped(entry, &mut File::create(to)?, cap, deadline).context("unpacking it")?;
    if n != size {
        bail!("its zip says {size} bytes and holds {n}");
    }
    Ok(n)
}

/// Whether `tar` starts with a plain tar header (ustar, its checksum right), as the wrapper's
/// does.
pub(super) fn plain_tar(tar: &Path) -> bool {
    let mut h = [0u8; 512];
    if File::open(tar).and_then(|mut f| f.read_exact(&mut h)).is_err() || &h[257..262] != b"ustar" {
        return false;
    }
    let said = std::str::from_utf8(&h[148..156]).ok().and_then(|s| u64::from_str_radix(s.trim_matches([' ', '\0']), 8).ok());
    let sum: u64 = h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
    said == Some(sum)
}

/// Carry the completed source run's report and validated output into the new run's own files.
/// The verdict still stands if old evidence is missing, just as it does when GitHub omits it.
pub(super) fn reuse_evidence(a: &super::Ask, earlier: u64, log: &Path) {
    if earlier == a.run {
        return;
    }
    let Some(logs) = log.parent() else { return };
    let from = crate::ci::log_file(logs, earlier, Some(&a.job.id));
    let carry_log = || -> Result<()> {
        let mut old = File::open(&from)?.take(super::LOG_MAX as u64);
        std::io::copy(&mut old, &mut crate::ci_worker::open_log_to_append(log)?)?;
        Ok(())
    };
    if let Err(e) = carry_log() {
        super::say(log, &format!("microforge: could not carry forward GitHub's report: {e:#}\n"));
    }
    let held = crate::ci::out_dir(&from);
    if held.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        crate::ci::log_out(log, crate::ci::collect_out(&held, &crate::ci::out_dir(log)));
    }
}

/// mf's side: what came of the box's tar, into the run's `.out` as a home box's goes, and said in
/// the job's log. `tar`: where the feed put it; `said`: the box's result of it.
pub(super) fn keep(log: &Path, tar: &Path, said: Option<OutSaid>) {
    use crate::ci::{OutKept, log_out, out_dir, unpack_out};
    let kept = match said {
        Some(OutSaid::Dropped(why)) => Ok(OutKept::Dropped(why.chars().take(500).collect())),
        _ if tar.with_extension("toobig").exists() => Ok(OutKept::Dropped(too_big())),
        // The wrapper's pack step runs even when checkout failed and leaves an empty out.tar:
        // only a box that itself said Got(0) makes that no output, not a malformed tar (mf-uz8b).
        Some(OutSaid::Got(0)) if tar.metadata().is_ok_and(|m| m.len() == 0) => Ok(OutKept::Empty),
        _ if tar.exists() && !plain_tar(tar) => Ok(OutKept::Dropped("it is not a plain tar".into())),
        _ if tar.exists() => unpack_out(tar, &tar.with_extension("unpacked"), &out_dir(log)),
        Some(OutSaid::Got(_)) => Ok(OutKept::Dropped("its GitHub box fetched it, but it never reached mf".into())),
        None => return,
    };
    log_out(log, kept);
}
