#!/bin/bash
set -eo pipefail
export MF_BASE='b09e3b914d7607312de3fa12646daf904aad89db'
export MF_JOB='ci/test'
export MF_REF='refs/heads/mf/microforge/14348/ci/test-1-377915a5'
export MF_SHA='850f1cdb7dcf9af53432dda4a5ed5bc3644e7164'
export MF_TEST_PART='1/2'
echo '::: step 1: scripts parse'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'for f in deploy/*.sh; do sh -n "$f"; done'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
echo '::: step 2: clippy'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'cargo clippy --offline --locked --all-targets --quiet -- -D warnings'
) || c=$?
printf '\n::: step 2: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
echo '::: step 3: build'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'cargo build --offline --locked --quiet'
) || c=$?
printf '\n::: step 3: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
echo '::: step 4: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 4: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
