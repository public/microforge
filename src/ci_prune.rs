//! What a job box drops from its warm cargo target directory before wicket publishes it as the
//! key's next base (mf-ca4n). Wicket saves the directory as the box ends, so the box's bootstrap
//! runs this after the job, only for a directory that publishes (a branch's writes are discarded).
//!
//! A base only has to hold what a later build can start from. Dropped, in a directory that is a
//! cargo target (it has `CACHEDIR.TAG`):
//! - `tmp/` (integration tests' scratch, `CARGO_TARGET_TMPDIR`);
//! - each profile's `incremental/` (rustc's incremental state: the largest part of a profile, and a
//!   checkout with new mtimes, as mf's warm jobs make, rebuilds its own crates from it anyway);
//! - the units of a profile's `.fingerprint/`, `build/` and `deps/` that this job neither wrote nor
//!   read: stale hashes of earlier commits (a bumped dependency, changed features) that no build
//!   will ask for again. A unit is a hash (the 16 hex digits cargo ends each name with), whatever
//!   the names it has in the three directories.
//!
//! "Read" needs the filesystem to record reads (atime). A probe checks that it does, the way real
//! files would show it (a file read twice a second apart, atime already after its mtime and ctime:
//! under `relatime` the second read shows none). If it doesn't (gVisor, noatime), a read unit can't
//! be told from a stale one: the units stay while the base is within a cap (4 GiB, `MF_WARM_CAP_KB`),
//! and above it the base is published clean, keeping only the units this job wrote (mf-sa6t). Either
//! way the log says how much went and why not. A base over 4 GiB (`MF_WARM_WARN_KB`) after the prune
//! says so in the log; mf reads the `warm: base` line for the queue page.
//! A cargo target is recognised by `CACHEDIR.TAG`, `.rustc_info.json` or a profile's `.fingerprint/`:
//! cargo writes the tag only when it creates the directory, which a mounted base never needs. Anything it
//! doesn't recognise (a directory with no `CACHEDIR.TAG`, a name without a hash) is left alone.

use crate::ci_spawn::{BOX_DIR, Warm};
use anyhow::Result;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The file in a job box's directory that holds its prune script, for its bootstrap.
pub const FILE: &str = ".mf-warm-prune";

/// The file deploy/ci-units.sh writes in the job box's directory: the unit hashes of this build as
/// cargo reports them (`--message-format=json`, reused units too), which the prune keeps where reads
/// aren't recorded (mf-sa6t).
pub const UNITS_FILE: &str = ".mf-units";

/// The file the bootstrap touches when the job starts: a unit with a file newer than it, or read
/// since, was used by this build.
pub const START_FILE: &str = ".mf-job-start";

/// The shell function: `mf_prune <directory> <start marker>`. `MF_PRUNE_ATIME=yes|no` skips the
/// probe (for tests, whose directories sit on whatever filesystem they sit on).
const FUNCTION: &str = r#"mf_prune() {
  t=$1; m=$2; key=${4:-}; budget_kb=${5:-0}; bps=${6:-0}
  [ -d "$t" ] || return 0
  # cargo writes CACHEDIR.TAG only when it creates the target directory: a mounted warm base
  # exists already, so a base never has it (mf-sa6t). Its other marks stand in for it.
  is_target=no
  if [ -f "$t/CACHEDIR.TAG" ] || [ -f "$t/.rustc_info.json" ]; then is_target=yes
  else for f in "$t"/*/.fingerprint "$t"/*/*/.fingerprint; do [ -d "$f" ] && is_target=yes && break; done; fi
  [ "$is_target" = yes ] || { echo "microforge: warm: $t is not a cargo target directory (no CACHEDIR.TAG, .rustc_info.json or .fingerprint/): published whole"; return 0; }
  freed=0 units=0 what= note=
  cap=${3:-${MF_WARM_CAP_KB:-4194304}}
  drop() { k=$(du -sk "$1" 2>/dev/null | cut -f1); rm -rf "$1" 2>/dev/null; freed=$((freed + ${k:-0})); }
  if [ -d "$t/tmp" ]; then drop "$t/tmp"; what="$what tmp/"; fi
  tracked=no
  case "${MF_PRUNE_ATIME:-probe}" in
    yes) tracked=yes ;;
    no) ;;
    *) p="$t/.mf-atime-probe"
       # relatime updates a read's atime only when it is not after the file's mtime and ctime (or is a
       # day old): so one read first, to put atime after both (a touch sets ctime to now), then a
       # second a second later, which it records only where every read is.
       echo x > "$p" && touch -m -d '2 hours ago' "$p" && cat "$p" > /dev/null && a=$(stat -c %X "$p") \
         && sleep 1 && cat "$p" > /dev/null && b=$(stat -c %X "$p") && [ "$b" -gt "$a" ] && tracked=yes
       rm -f "$p" ;;
  esac
  for prof in "$t"/*/ "$t"/*/*/; do
    prof=${prof%/}
    [ -d "$prof/.fingerprint" ] && [ -d "$prof/deps" ] || continue
    if [ -d "$prof/incremental" ]; then drop "$prof/incremental"; case "$what" in *incremental/*) ;; *) what="$what incremental/" ;; esac; fi
  done
  # What a unit's files must be to count as this build's: written since the job started, and where
  # reads are recorded, read since. Where they aren't (gVisor, noatime) a unit this build only
  # read looks like a stale one, so nothing is dropped by it unless the base is over the cap, when
  # it is published clean: only what this job wrote stays, and the next main build writes the rest
  # again (a base is one build's worth either way).
  size=$(du -sk "$t" 2>/dev/null | cut -f1); size=${size:-0}
  find_used="-newer $m -o -anewer $m"
  l="${m%/*}/@UNITS@"
  nohow=""
  if [ -s "$l" ]; then mode=listed; note="kept the $(wc -l < "$l") unit hash(es) cargo named for this build, whether reads are recorded or not"
  else
    nohow='; no units list was written: run "$MF_UNITS_SH" after the job'"'"'s cargo builds to write one'
    if [ ! -e "$m" ]; then mode=none; note="stale units kept: no job start marker, so what this job wrote can't be told"
    elif [ "$tracked" = yes ]; then mode=reads
    elif [ "$size" -le "$cap" ]; then mode=none; note="stale units kept: reads aren't recorded here, and the base is $((size / 1024)) MiB, within the $((cap / 1024)) MiB cap"
    else mode=clean; find_used="-newer $m"; note="reads aren't recorded here and the base was $((size / 1024)) MiB, over the $((cap / 1024)) MiB cap: published clean, only what this job wrote kept"; fi
  fi
  for prof in "$t"/*/ "$t"/*/*/; do
    prof=${prof%/}
    [ -d "$prof/.fingerprint" ] && [ -d "$prof/deps" ] || continue
    [ "$mode" != none ] || continue
    used=$(mktemp "${TMPDIR:-/tmp}/mf-prune.XXXXXX") || continue
    for r in .fingerprint build deps; do
      [ -d "$prof/$r" ] || continue
      find "$prof/$r" -type f \( $find_used \) -printf '%P\n' 2>/dev/null | cut -d/ -f1
    done | sed -n 's/.*-\([0-9a-f]\{16\}\)\(\..*\)\{0,1\}$/\1/p' | sort -u > "$used"
    [ "$mode" != listed ] || { sort -u "$l" "$used" -o "$used"; }
    if [ ! -s "$used" ]; then note="stale units kept: no unit was touched by this job"; rm -f "$used"; continue; fi
    gone=$(mktemp "${TMPDIR:-/tmp}/mf-prune.XXXXXX") || { rm -f "$used"; continue; }
    for r in .fingerprint build deps; do
      for e in "$prof/$r"/*; do
        [ -e "$e" ] || continue
        n=${e##*/}
        [[ $n =~ -([0-9a-f]{16})(\..*)?$ ]] || continue
        h=${BASH_REMATCH[1]}
        grep -qxF "$h" "$used" && continue
        drop "$e"; echo "$h" >> "$gone"
      done
    done
    units=$((units + $(sort -u "$gone" | wc -l)))
    rm -f "$used" "$gone"
  done
  [ "$units" -eq 0 ] || what="$what $units stale unit(s)"
  after=$(du -sk "$t" 2>/dev/null | cut -f1); after=${after:-0}
  echo "microforge: warm: pruned $t before it is published: dropped $((freed / 1024)) MiB (${freed} KiB;${what:- nothing}${note:+; $note}${nohow}); base $((size / 1024)) MiB before, $((after / 1024)) MiB after"
  copy=
  [ "$bps" -le 0 ] || copy="; copy ~$((after * 1024 / bps)) s at $((bps / 1000000)) MB/s"
  echo "microforge: warm: base $t: ${after} KiB (key ${key:-none}; built ${size} KiB; cap ${cap} KiB${copy})"
  if [ "$after" -gt "${MF_WARM_WARN_KB:-4194304}" ]; then
    echo "microforge: warm: WARNING: the base $t is $((after / 1024)) MiB, over $(( ${MF_WARM_WARN_KB:-4194304} / 1024 )) MiB: every job box copies it before it starts, and past a few GB that is slower than wicket's start limit"
  elif [ "$budget_kb" -gt 0 ] && [ "$after" -gt "$budget_kb" ]; then
    echo "microforge: warm: WARNING: the base $t is $((after / 1024)) MiB, which takes${copy#; copy} to copy into a job box: over the start budget, wicket's start limit is 120 s"
  fi
}
"#;

/// One publishing warm directory for the prune script: its path, its key, and the size above which
/// a base without a unit list is published clean (KiB; None: the default of 4 GiB).
pub struct Target<'a> {
    pub path: &'a str,
    pub key: &'a str,
    pub cap_kib: Option<u64>,
    /// What copies into a box within the start budget, KiB (0: unknown), and the speed assumed.
    pub budget_kib: u64,
    pub copy_bps: u64,
}

/// The script for a box's publishing warm directories at `paths`, as the bootstrap runs it after
/// the job. A path in the box's own directory is `"$MF_BOX"/...`, as the warm probe has it.
#[cfg(test)]
pub fn script(paths: &[&str]) -> String {
    script_for_targets(&paths.iter().map(|p| Target { path: p, key: "", cap_kib: None, budget_kib: 0, copy_bps: 0 }).collect::<Vec<_>>())
}

pub fn script_for_targets(targets: &[Target]) -> String {
    let q = |p: &str| format!("'{}'", p.replace('\'', r"'\''"));
    let mut s = FUNCTION.replace("@UNITS@", UNITS_FILE);
    for t in targets {
        let at = match t.path.strip_prefix(BOX_DIR).and_then(|r| r.strip_prefix('/')) {
            Some(rest) => format!("\"$MF_BOX\"/{}", q(rest)),
            None => q(t.path),
        };
        let cap = t.cap_kib.map(|c| c.to_string()).unwrap_or_default();
        s.push_str(&format!("mf_prune {at} \"$MF_BOX/{START_FILE}\" '{cap}' {} {} {}\n", q(t.key), t.budget_kib, t.copy_bps));
    }
    s
}

/// The file in a job box's directory that lists a build's units for any repo's job (mf-sa6t): the
/// job runs `"$MF_UNITS_SH"` (its path is in that variable) after its builds. See docs/how-to/ci-runners.md,
/// "Warm base size". A box with no publishing warm directory gets a script that does nothing.
pub const UNITS_SH_FILE: &str = ".mf-units.sh";

/// deploy/ci-units.sh, which is also what mf's own CI runs.
const UNITS_SH: &str = include_str!("../deploy/ci-units.sh");

/// Writes the box's prune script when any of its warm directories publishes, and its units script
/// always (a stub when nothing publishes). `cap` gives a key's cap in KiB, if mf has measured one.
pub fn write(boxdir: &Path, warm: &[Warm], cap: impl Fn(&str) -> Option<u64>, copy_bps: u64) -> Result<()> {
    let budget_kib = copy_budget_kib(copy_bps);
    let targets: Vec<Target> = warm.iter().filter(|w| w.publish).map(|w| Target { path: &w.path, key: &w.key, cap_kib: cap(&w.key), budget_kib, copy_bps }).collect();
    if !targets.is_empty() {
        std::fs::write(boxdir.join(FILE), script_for_targets(&targets))?;
    }
    let units = if targets.is_empty() { "#!/bin/sh\n# no publishing warm directory in this box: nothing to list\nexit 0\n" } else { UNITS_SH };
    // Jobs run it as "$MF_UNITS_SH" (the contract in docs/how-to/ci-runners.md), so it must be executable both as
    // written here and after tar carries the box directory into the box. The prune script beside
    // it is sourced, not executed.
    let path = boxdir.join(UNITS_SH_FILE);
    std::fs::write(&path, units)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The size past which a base warns, in KiB (the script's `MF_WARM_WARN_KB` default).
pub const WARN_KIB: u64 = 4 << 20;

/// The meta key holding each warm key's sizes: `{key: {"kib": last base, "built": last build before
/// pruning, "baseline": a clean build's size}}`.
const BASES: &str = "warm_bases";

/// The smallest cap a key gets from its baseline, KiB: a tiny clean build must not make a cap that
/// the next honest build exceeds.
const CAP_FLOOR_KIB: u64 = 512 << 10;

type Bases = serde_json::Map<String, serde_json::Value>;

fn bases(root: &Path) -> Bases {
    crate::store::open(root).ok().and_then(|c| crate::store::meta_get(&c, BASES).ok().flatten()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The largest size mf believes of a base, KiB (1 TiB): a bigger number in a log is no report.
const SIZE_MAX_KIB: u64 = 1 << 30;

/// What the prune's last line for `path` says: `microforge: warm: base <path>: <N> KiB (key ...;
/// built <B> KiB; ...)`: the base's size and what it was before pruning.
fn report(log: &str, path: &str) -> Option<(u64, Option<u64>)> {
    let rest = log.lines().rev().find_map(|l| l.strip_prefix(format!("microforge: warm: base {path}: ").as_str()))?;
    let kib = rest.split(" KiB").next()?.parse::<u64>().ok().filter(|&k| k <= SIZE_MAX_KIB)?;
    let built = rest.split("built ").nth(1).and_then(|t| t.split(" KiB").next()).and_then(|n| n.parse::<u64>().ok()).filter(|&k| k <= SIZE_MAX_KIB);
    Some((kib, built))
}

/// Records what a job's log reports of the bases it published, for the queue page and each key's
/// cap: the size, and, when the job started on no base (a new key: a clean build, as mf's own record
/// of the box's start says), that size before pruning as the key's baseline.
///
/// Only for `publishing` directories (path, key) as mf asked for them: the key is mf's, never read
/// from the log, so a branch job (nothing publishes) or a line for another path changes nothing.
/// A publishing job's own code can still print a prune line of its own; the numbers are bounded.
pub fn record_base(root: &Path, publishing: &[(String, String)], cold: &dyn Fn(&str) -> bool, log: &str) -> Result<()> {
    let mut map = bases(root);
    let mut changed = false;
    for (path, key) in publishing {
        let Some((kib, built)) = report(log, path) else { continue };
        let e = map.entry(key.clone()).or_insert_with(|| serde_json::json!({}));
        e["kib"] = kib.into();
        if let Some(b) = built {
            e["built"] = b.into();
            if cold(path) {
                e["baseline"] = b.into();
            }
        }
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let c = crate::store::open(root)?;
    crate::store::meta_set(&c, BASES, Some(&serde_json::to_string(&map)?))
}

/// The speed assumed for a node whose copies mf hasn't measured, bytes/s: slower than the 100-150
/// MB/s seen on home1, so an unmeasured node errs towards warning.
pub const DEFAULT_COPY_BPS: u64 = 60_000_000;

/// Wicket's start limit for a box, seconds (`did not start the box within 120 s`).
pub const START_LIMIT_S: u64 = 120;

/// The share of the start limit a base's copy may take: half, or `MF_WARM_COPY_BUDGET_S`.
pub fn copy_budget_s() -> u64 {
    std::env::var("MF_WARM_COPY_BUDGET_S").ok().and_then(|v| v.parse().ok()).filter(|&s| s > 0).unwrap_or(START_LIMIT_S / 2)
}

/// A base of `kib` copies in this many seconds at `bps` bytes/s.
pub fn copy_secs(kib: u64, bps: u64) -> u64 {
    kib.saturating_mul(1024).div_ceil(bps.max(1))
}

/// What copies into a box within the budget at `bps`, KiB.
fn copy_budget_kib(bps: u64) -> u64 {
    bps * copy_budget_s() / 1024
}

const SPEEDS: &str = "warm_copy_bps";

fn speeds(root: &Path) -> Bases {
    crate::store::open(root).ok().and_then(|c| crate::store::meta_get(&c, SPEEDS).ok().flatten()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The slowest measured node's copy speed, bytes/s, or the default while none is measured: a cap
/// and a warning must hold on any node a job may land on.
pub fn slowest_bps(root: &Path) -> u64 {
    speeds(root).values().filter_map(|v| v.as_u64()).map(|v| v.clamp(BPS_MIN, BPS_MAX)).min().unwrap_or(DEFAULT_COPY_BPS)
}

/// The slowest and fastest copy speed mf believes, bytes/s: a sample outside is clamped, so no
/// timing can make a cap 0 or unbounded.
const BPS_MIN: u64 = 10_000_000;
const BPS_MAX: u64 = 2_000_000_000;

/// Learns a node's copy speed from mf's own measure of a job box's start: `start` is the seconds
/// from spawn to payload fetch and the KiB of the bases it started with (all of them: wicket copies
/// each). The time includes the box's boot, so it errs slow. A sample is ignored when it isn't a
/// number, when the base is under 256 MiB (the boot dominates), or when the start took the whole
/// limit or more (a box held for room says nothing of a copy); it is clamped to 10 MB/s..2 GB/s
/// and averaged with the node's last.
pub fn record_copy(root: &Path, node: &str, start: (f64, u64)) -> Result<()> {
    let (took, kib) = start;
    if !took.is_finite() || took <= 0.0 || took >= START_LIMIT_S as f64 || kib < 256 << 10 {
        return Ok(());
    }
    let sample = ((kib as f64 * 1024.0 / took) as u64).clamp(BPS_MIN, BPS_MAX);
    let c = crate::store::open(root)?;
    let mut map = speeds(root);
    let merged = map.get(node).and_then(|v| v.as_u64()).map_or(sample, |old| old.min(BPS_MAX).saturating_add(sample) / 2).clamp(BPS_MIN, BPS_MAX);
    map.insert(node.to_string(), merged.into());
    crate::store::meta_set(&c, SPEEDS, Some(&serde_json::to_string(&map)?))
}

/// A key's cap, KiB, for a base published without a units list: twice its baseline (a clean
/// build's size; 4 GiB until one was seen), at least [`CAP_FLOOR_KIB`], and never more than what
/// copies into a box within the start budget at the slowest node's speed: a cap where a copy can't
/// start would only make the base a failure (mf-sa6t).
pub fn cap_for(root: &Path, key: &str) -> Option<u64> {
    let by_build = bases(root).get(key).and_then(|v| v.get("baseline")?.as_u64()).map_or(WARN_KIB, |b| (b * 2).max(CAP_FLOOR_KIB));
    Some(by_build.min(copy_budget_kib(slowest_bps(root))))
}

/// The repo a warm key is of: its second segment after the version prefix.
pub fn key_repo(key: &str) -> Option<&str> {
    key.strip_prefix(crate::ci_spawn::WARM_KEY_PREFIX)?.split('/').next().filter(|r| !r.is_empty())
}

/// The queue page's line on each key's base: its size, the clean build it is measured against, and
/// what a job box's copy of it takes at the slowest node's speed.
pub fn sizes_text(root: &Path) -> String {
    sizes_text_of(root, |_| true)
}

/// [`sizes_text`] for the keys whose repo `keep` takes (a key with no repo passes None).
pub fn sizes_text_of(root: &Path, keep: impl Fn(Option<&str>) -> bool) -> String {
    let mib = |k: u64| k / 1024;
    let bps = slowest_bps(root);
    bases(root)
        .iter()
        .filter(|(k, _)| keep(key_repo(k)))
        .filter_map(|(k, v)| {
            let kib = v.get("kib")?.as_u64()?;
            let from = v.get("baseline").and_then(|b| b.as_u64()).map_or(String::new(), |b| format!(", clean build {} MiB", mib(b)));
            Some(format!("{k}: {} MiB{from}, ~{} s to copy at {} MB/s", mib(kib), copy_secs(kib, bps), bps / 1_000_000))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// What the queue page warns of: each key's base over [`WARN_KIB`], or whose copy would take more
/// than the start budget at the slowest node's speed; empty when none is.
pub fn warning(root: &Path) -> String {
    warning_of(root, |_| true)
}

/// [`warning`] for the keys whose repo `keep` takes (a key with no repo passes None).
pub fn warning_of(root: &Path, keep: impl Fn(Option<&str>) -> bool) -> String {
    let (bps, budget) = (slowest_bps(root), copy_budget_s());
    bases(root)
        .iter()
        .filter(|(k, _)| keep(key_repo(k)))
        .filter_map(|(k, v)| {
            let kib = v.get("kib")?.as_u64()?;
            let secs = copy_secs(kib, bps);
            (kib > WARN_KIB || secs > budget).then(|| format!("warm base {k} is {:.1} GiB: ~{secs} s to copy into a job box at {} MB/s, against wicket's {START_LIMIT_S} s start limit (warns over {} GiB or {budget} s)", kib as f64 / (1u64 << 20) as f64, bps / 1_000_000, WARN_KIB >> 20))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests;
