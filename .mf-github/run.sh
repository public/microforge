#!/bin/bash
set -eo pipefail
export MF_BASE='b6fa540e58e6767ab57f0182072e2922a7ec8cfa'
export MF_JOB='ci/test2'
export MF_REF='refs/heads/mf/microforge/13911/ci/test2-1-69010e7d'
export MF_SHA='e32dfe13f6a10b41805237e2f46b38e218fe8dba'
export MF_TEST_PART='2/2'
echo '::: step 1: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
