//! mf's memory in its own log (mf-7dcd): its box holds secrets, so nobody can look inside it for what
//! fills it. A line every [`EVERY`], and one when the box's anonymous memory passes the highest a
//! line has said by [`STEP_MIB`]. Plain sums only: no arguments, repositories or paths.
//!
//! A tick reads /proc/meminfo; each process's /proc/<pid>/smaps is read for a line only. What can't be
//! read is left out, or there is no line (there is no /proc off Linux).

use std::collections::HashMap;
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(300);
const STEP_MIB: u64 = 100;

/// When the last line was, and the most anonymous memory a line has said.
#[derive(Default)]
pub(crate) struct MemoryLog {
    last: Option<Instant>,
    high: u64,
}

impl MemoryLog {
    /// Writes a line if one is due.
    pub(crate) fn tick(&mut self) {
        let Some((anon, file)) = machine() else { return };
        if self.due(anon, Instant::now()) {
            eprintln!("{}", line(std::process::id(), anon, file));
        }
    }

    fn due(&mut self, anon: u64, now: Instant) -> bool {
        let due = anon >= self.high + STEP_MIB || self.last.is_none_or(|l| now.duration_since(l) >= EVERY);
        if due {
            self.last = Some(now);
            self.high = self.high.max(anon);
        }
        due
    }
}

/// The anonymous and file memory of the whole machine (mf's box, in one), in MiB.
fn machine() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    Some((kib(&s, "AnonPages:") / 1024, kib(&s, "Cached:") / 1024))
}

/// The sum of every `<key> <n> kB` line.
fn kib(s: &str, key: &str) -> u64 {
    s.lines().filter_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).sum()
}

/// How many processes, and their anonymous and file memory in KiB.
#[derive(Default)]
struct Sum(u64, u64, u64);

impl Sum {
    fn add(&mut self, pid: u32) {
        // smaps, as gVisor has neither smaps_rollup nor RssAnon in status.
        let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/smaps")) else { return };
        let anon = kib(&s, "Anonymous:");
        self.0 += 1;
        self.1 += anon;
        self.2 += kib(&s, "Rss:").saturating_sub(anon);
    }

    fn said(&self) -> String {
        format!("{} anon {} file", self.1 / 1024, self.2 / 1024)
    }
}

/// The line: mf, its pooled git readers, everything else it started, and the machine. A file mapped
/// by several processes counts once in each, and once in the machine's.
fn line(mf: u32, anon: u64, file: u64) -> String {
    let (mut me, mut readers, mut others) = (Sum::default(), Sum::default(), Sum::default());
    me.add(mf);
    for pid in started_by(mf) {
        let reader = std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"--batch-command"));
        if reader { &mut readers } else { &mut others }.add(pid);
    }
    format!("mf memory (MiB): mf {}; {} git reader(s) {}; {} other process(es) {}; box {anon} anon {file} file", me.said(), readers.0, readers.said(), others.0, others.said())
}

/// Every process `root` started, and those they started.
fn started_by(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for pid in std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()) {
        // `pid (name) state ppid ...`: the name may hold spaces and brackets.
        let parent = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| s.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok());
        if let Some(p) = parent {
            children.entry(p).or_default().push(pid);
        }
    }
    let mut found = vec![];
    let mut next = vec![root];
    while let Some(p) = next.pop() {
        let c = children.remove(&p).unwrap_or_default();
        found.extend(&c);
        next.extend(c);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_due_every_five_minutes_and_at_a_new_high() {
        let (mut m, t) = (MemoryLog::default(), Instant::now());
        assert!(m.due(300, t), "the first");
        assert!(!m.due(399, t + Duration::from_secs(10)));
        assert!(m.due(400, t + Duration::from_secs(20)), "100 MiB past the highest said");
        assert!(!m.due(499, t + Duration::from_secs(30)));
        assert!(m.due(200, t + Duration::from_secs(320)), "five minutes after the last");
        assert!(!m.due(499, t + Duration::from_secs(330)), "the high stays");
    }

    #[test]
    fn a_line_tells_a_reader_from_another_process_and_names_neither() {
        use std::process::{Command, Stdio};
        // A process of its own to ask about: other tests start git processes too. Each of its two says
        // when it runs, and ends with the pipe.
        let script = "exec 3<&0; sh -c 'echo up; read x <&3' secret-name --batch-command & sh -c 'echo up; read x <&3' secret-name & wait";
        let mut sh = Command::new("sh").args(["-c", script]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut up = [0u8; 6];
        std::io::Read::read_exact(sh.stdout.as_mut().unwrap(), &mut up).unwrap();
        let said = line(sh.id(), 7, 8);
        drop(sh.stdin.take());
        let _ = sh.kill();
        sh.wait().unwrap();
        assert!(said.contains("; 1 git reader(s) ") && said.contains("; 1 other process(es) ") && said.ends_with("; box 7 anon 8 file"), "{said}");
        assert!(!said.contains("secret-name"), "{said}");
    }
}
