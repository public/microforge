#!/bin/bash
set -eo pipefail
export MF_BASE='0eee8e45311d850327fc05f7060d57381212f7a6'
export MF_JOB='ci/test2'
export MF_REF='refs/heads/mf/microforge/14023/ci/test2-1-1b2a2c37'
export MF_SHA='e8e6852625f04b378fb71288154f227a77a7a6e7'
export MF_TEST_PART='2/2'
echo '::: step 1: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
