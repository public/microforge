#!/bin/sh
# Whether CI's end-to-end tests have anything to test (mf-8sr.2): mf is one crate, so a branch
# whose diff against main touches nothing they exercise can't change their outcome. Exit 0 and say
# why when they must run, 1 (saying what changed) when they can be skipped.
#
# Reads MF_REF, MF_BASE (main's commit the run compares with) and MF_SHA, as CI jobs have them.
# Main, a run with no base, and a base this checkout doesn't have always run them.
set -u
if [ "${MF_REF:-}" = refs/heads/main ]; then
  echo "end-to-end tests run: main always runs them"
  exit 0
fi
if [ -z "${MF_BASE:-}" ] || [ -z "${MF_SHA:-}" ] || ! git cat-file -e "$MF_BASE^{commit}" 2>/dev/null; then
  echo "end-to-end tests run: no main commit to compare this branch with"
  exit 0
fi
changed=$(git diff --name-only "$MF_BASE...$MF_SHA") || { echo "end-to-end tests run: could not diff against main"; exit 0; }
# What they exercise: the code, what is compiled into it or run by the tests (skills/, assets/, packages/,
# deploy/, the backup scripts), the crate's manifests, and CI's own files. deploy/wicket/beads/ is
# another box's files, which no test reads.
hit=$(printf '%s\n' "$changed" | grep -v '^deploy/wicket/beads/' | grep -E '^(src/|tests/|Cargo\.(toml|lock)$|build\.rs$|skills/|assets/|packages/|deploy/|\.mf/|\.config/)' | head -5)
if [ -n "$hit" ]; then
  echo "end-to-end tests run: this branch changes what they exercise:"
  printf '  %s\n' $hit
  exit 0
fi
echo "end-to-end tests skipped: this branch changes none of what they exercise (src/, tests/, Cargo.*, build.rs, skills/, assets/, packages/, deploy/, .mf/); changed:"
printf '  %s\n' $changed
exit 1
