#!/bin/bash
set -eo pipefail
export MF_BASE='cd02fa68caa3daa124af91daf03895db732d858c'
export MF_JOB='ci/test2'
export MF_QUEUE_CANDIDATE='1'
export MF_REF='refs/heads/mf/microforge/14372/ci/test2-1-a7f2e860'
export MF_SHA='a6cccc3532f9b717425146e44c19f7f96e7fadb4'
export MF_TEST_PART='2/2'
echo '::: step 1: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
