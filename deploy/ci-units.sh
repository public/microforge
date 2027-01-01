#!/bin/sh
# Lists the cargo units of this job's builds for the warm prune (mf-sa6t, ci_prune.rs). mf puts
# this script in every job box as "$MF_UNITS_SH"; mf's own CI runs it from deploy/ci-tests.sh.
#
# Why: the prune drops the units of a warm cargo target that this job's build didn't use, and a
# reused unit leaves no trace on disk (mtime unchanged, and gVisor records no atime). Cargo's
# `--message-format=json` names every artifact of a build, reused ones too; this takes their hashes.
#
# The contract (docs/how-to/ci-runners.md, "Warm base size"):
#   * the file is $MF_BOX/.mf-units: one unit hash (16 hex digits) per line, sorted, unique;
#   * write it AFTER the job's cargo builds, with the SAME cargo arguments (features, --workspace,
#     profile, --target): a unit built with other arguments has another hash and would be dropped;
#   * the prune runs when the job ends and keeps exactly these units (and what the job wrote);
#     no file, an empty one: the prune falls back to its per-key size cap;
#   * only a successful build counts: each cargo command must exit 0 and end with build-finished
#     success:true (stdin mode: that line too); on any failure NO list is left (an earlier one is
#     removed) and the prune uses its cap; the list is written whole (tmp, then mv) or not at all;
#   * best effort and never fails the job: this script always exits 0.
#
# Usage:
#   "$MF_UNITS_SH" 'build --release' 'test --no-run --workspace'   each argument: one cargo
#                                       command line (without `cargo`), run with --offline --locked
#                                       --message-format=json unless the line already has them
#                                       (quick when everything is fresh)
#   "$MF_UNITS_SH"                      no arguments: clippy --all-targets, build, test --no-run
#   cargo build --message-format=json | "$MF_UNITS_SH" -   hashes from JSON already produced (stdin)
# Only for a job box (MF_BOX set).
[ -n "${MF_BOX:-}" ] || exit 0
list="$MF_BOX/.mf-units"
tmp="$list.tmp.$$"
out="$list.json.$$"
err="$list.err.$$"
trap 'rm -f "$tmp" "$out" "$err"' EXIT
: > "$tmp"
# fail WHY: no list at all (an earlier one removed too): a list from a failed or partial build would
# have the prune drop units the build reused. The list is written whole or not at all.
fail() { rm -f "$list"; echo "ci-units: no unit list: $1; the warm prune falls back to its size cap"; exit 0; }
# add_executables: a plain bin or example's compiler-artifact names only its un-hashed top-level
# executable (target/debug/fp); the unit itself is the hashed file cargo hard-links to it
# (deps/fp-<hash>, or examples/ex-<hash> for an example). Record that unit's hash by the link,
# rather than sweeping the directory for every name (mf-rqdy).
add_executables() {
  grep -o '"executable":"[^"]*"' "$out" | sed 's/^"executable":"//;s/"$//' | while IFS= read -r exe; do
    [ -e "$exe" ] || continue
    base=${exe##*/}
    dir=${exe%/*}
    # Cargo names the hashed unit with underscores when the bin/example name has hyphens
    # (my-bin -> deps/my_bin-<hash>), so look for both spellings by inode.
    us=$(printf '%s' "$base" | tr '-' '_')
    for name in "$base" "$us"; do
      for f in "$dir/$name"-* "$dir/deps/$name"-* "$dir/examples/$name"-*; do
        [ -e "$f" ] || continue
        [ "$f" -ef "$exe" ] || continue
        n=${f##*/}
        h=${n#"$name"-}
        h=${h%%.*}
        [ ${#h} -eq 16 ] || continue
        case "$h" in *[!0-9a-f]*) continue ;; esac
        echo "$h"
      done
    done
  done | sort -u >> "$tmp"
}
# add: the hashes of the JSON in $out, if its build finished with success.
add() {
  grep -q '"reason":"build-finished","success":true' "$out" || fail "$1 did not finish successfully"
  grep -o '/\(deps\|build\)/[^"/]*-[0-9a-f]\{16\}' "$out" | sed 's/.*-//' >> "$tmp"
  add_executables
}
if [ "${1:-}" = "-" ]; then
  cat > "$out"
  add "the JSON on stdin"
else
  [ $# -gt 0 ] || set -- "clippy --all-targets" "build" "test --no-run"
  for c in "$@"; do
    # Put the script's own flags before a `--` separator (arguments after -- go to the test binary
    # or clippy), and accept --offline/--locked only from words before --: cargo refuses a flag
    # given twice (mf-7q9n).
    before=$c
    after=
    case " $c " in
      *" -- "*) before=${c%% -- *}; after=" -- ${c#* -- }" ;;
    esac
    extra=
    case " $before " in *" --offline "*) ;; *) extra="$extra --offline" ;; esac
    case " $before " in *" --locked "*) ;; *) extra="$extra --locked" ;; esac
    # shellcheck disable=SC2086
    if ! CARGO_TERM_COLOR=never cargo $before $extra --message-format=json $after > "$out" 2> "$err"; then
      why=$(grep -m1 '^error' "$err" 2>/dev/null | tr -d '\r' || tail -n 1 "$err" 2>/dev/null | tr -d '\r')
      fail "cargo $c failed${why:+: $why}"
    fi
    add "cargo $c"
  done
fi
# A second call adds to the list of the first (a job may call this once per build).
[ ! -s "$list" ] || cat "$list" >> "$tmp"
if [ -s "$tmp" ]; then
  sort -u "$tmp" > "$tmp.s" && mv "$tmp.s" "$list" || fail "writing the list"
  echo "ci-units: $(wc -l < "$list") unit hashes in this build, for the warm prune"
else
  fail "cargo named no units"
fi
exit 0
