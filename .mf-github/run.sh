#!/bin/bash
set -eo pipefail
export MF_BASE='0eee8e45311d850327fc05f7060d57381212f7a6'
export MF_JOB='ci/test2'
export MF_REF='refs/heads/mf/microforge/14024/ci/test2-1-cbf9d7e3'
export MF_SHA='6778965abe00156491d73c713dade0caf594ae7b'
export MF_TEST_PART='2/2'
echo '::: step 1: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
