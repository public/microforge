#!/bin/bash
set -eo pipefail
export MF_BASE='f9b9fe9298a75fb05d210d6700b28d83520a9239'
export MF_JOB='ci/test2'
export MF_REF='refs/heads/mf/microforge/14198/ci/test2-1-eb833e51'
export MF_SHA='5ebe841adf0e08ac91a95ae000aed002a43cd4df'
export MF_TEST_PART='2/2'
echo '::: step 1: tests'
t0=$SECONDS; c=0
(
  cd "$MF_WORK"/'.'
  bash -eo pipefail -c 'sh deploy/ci-tests.sh'
) || c=$?
printf '\n::: step 1: exit %s after %ss\n' "$c" "$((SECONDS - t0))"
[ "$c" = 0 ] || exit "$c"
