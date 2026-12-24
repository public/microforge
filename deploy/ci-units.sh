#!/bin/sh
# Lists the cargo units of this job's builds for the warm prune (mf-sa6t, ci_prune.rs). mf puts
# this script in every job box as "$MF_UNITS_SH"; mf's own CI runs it from deploy/ci-tests.sh.
#
# Why: the prune drops the units of a warm cargo target that this job's build didn't use, and a
# reused unit leaves no trace on disk (mtime unchanged, and gVisor records no atime). Cargo's
# `--message-format=json` names every artifact of a build, reused ones too; this takes their hashes.
#
# The contract (docs/manual.md, "Warm base size"):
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
#                                       --message-format=json (quick when everything is fresh)
#   "$MF_UNITS_SH"                      no arguments: clippy --all-targets, build, test --no-run
#   cargo build --message-format=json | "$MF_UNITS_SH" -   hashes from JSON already produced (stdin)
# Only for a job box (MF_BOX set).
[ -n "${MF_BOX:-}" ] || exit 0
list="$MF_BOX/.mf-units"
tmp="$list.tmp.$$"
out="$list.json.$$"
trap 'rm -f "$tmp" "$out"' EXIT
: > "$tmp"
# fail WHY: no list at all (an earlier one removed too): a list from a failed or partial build would
# have the prune drop units the build reused. The list is written whole or not at all.
fail() { rm -f "$list"; echo "ci-units: no unit list: $1; the warm prune falls back to its size cap"; exit 0; }
# add: the hashes of the JSON in $out, if its build finished with success.
add() {
  grep -q '"reason":"build-finished","success":true' "$out" || fail "$1 did not finish successfully"
  grep -o '/\(deps\|build\)/[^"/]*-[0-9a-f]\{16\}' "$out" | sed 's/.*-//' >> "$tmp"
}
if [ "${1:-}" = "-" ]; then
  cat > "$out"
  add "the JSON on stdin"
else
  [ $# -gt 0 ] || set -- "clippy --all-targets" "build" "test --no-run"
  for c in "$@"; do
    # shellcheck disable=SC2086
    cargo $c --offline --locked --message-format=json > "$out" 2>/dev/null || fail "cargo $c failed"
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
