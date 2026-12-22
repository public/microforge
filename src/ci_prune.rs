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
//! under `relatime` the second read shows none);
//! if it doesn't, or nothing at all was touched, no unit is dropped and the log says so. Anything it
//! doesn't recognise (a directory with no `CACHEDIR.TAG`, a name without a hash) is left alone.

use crate::ci_spawn::{BOX_DIR, Warm};
use anyhow::Result;
use std::path::Path;

/// The file in a job box's directory that holds its prune script, for its bootstrap.
pub const FILE: &str = ".mf-warm-prune";

/// The file the bootstrap touches when the job starts: a unit with a file newer than it, or read
/// since, was used by this build.
pub const START_FILE: &str = ".mf-job-start";

/// The shell function: `mf_prune <directory> <start marker>`. `MF_PRUNE_ATIME=yes|no` skips the
/// probe (for tests, whose directories sit on whatever filesystem they sit on).
const FUNCTION: &str = r#"mf_prune() {
  t=$1; m=$2
  [ -d "$t" ] || return 0
  [ -f "$t/CACHEDIR.TAG" ] || { echo "microforge: warm: $t is not a cargo target directory (no CACHEDIR.TAG): published whole"; return 0; }
  freed=0 units=0 what= note=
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
  [ "$tracked" = yes ] && [ -e "$m" ] || note="stale units kept: reads aren't recorded here"
  for prof in "$t"/*/ "$t"/*/*/; do
    prof=${prof%/}
    [ -d "$prof/.fingerprint" ] && [ -d "$prof/deps" ] || continue
    if [ -d "$prof/incremental" ]; then drop "$prof/incremental"; case "$what" in *incremental/*) ;; *) what="$what incremental/" ;; esac; fi
    [ -z "$note" ] || continue
    used=$(mktemp "${TMPDIR:-/tmp}/mf-prune.XXXXXX") || continue
    for r in .fingerprint build deps; do
      [ -d "$prof/$r" ] || continue
      find "$prof/$r" -type f \( -newer "$m" -o -anewer "$m" \) -printf '%P\n' 2>/dev/null | cut -d/ -f1
    done | sed -n 's/.*-\([0-9a-f]\{16\}\)\(\..*\)\{0,1\}$/\1/p' | sort -u > "$used"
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
  echo "microforge: warm: pruned $t before it is published: dropped $((freed / 1024)) MiB (${freed} KiB;${what:- nothing}${note:+; $note})"
}
"#;

/// The script for a box's publishing warm directories at `paths`, as the bootstrap runs it after
/// the job. A path in the box's own directory is `"$MF_BOX"/...`, as the warm probe has it.
pub fn script(paths: &[&str]) -> String {
    let q = |p: &str| format!("'{}'", p.replace('\'', r"'\''"));
    let mut s = FUNCTION.to_string();
    for p in paths {
        let at = match p.strip_prefix(BOX_DIR).and_then(|r| r.strip_prefix('/')) {
            Some(rest) => format!("\"$MF_BOX\"/{}", q(rest)),
            None => q(p),
        };
        s.push_str(&format!("mf_prune {at} \"$MF_BOX/{START_FILE}\"\n"));
    }
    s
}

/// Writes the box's prune script when any of its warm directories publishes; none otherwise.
pub fn write(boxdir: &Path, warm: &[Warm]) -> Result<()> {
    let paths: Vec<&str> = warm
        .iter()
        .filter(|w| w.publish)
        .map(|w| w.path.as_str())
        .collect();
    if !paths.is_empty() {
        std::fs::write(boxdir.join(FILE), script(&paths))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
