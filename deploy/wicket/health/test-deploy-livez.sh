#!/bin/sh
# mf-78k review: deploy's "is the new process up" probes use /livez, outside the request slots, so
# a busy server (whose /healthz is 503 mf is busy) is not rolled back. The old forge's preflight
# and rollback probes stay on /healthz.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
for f in deploy/wicket/deploy.sh deploy/deploy.sh deploy/wicket/program/mf-start; do
  grep -q '/livez' "$repo/$f" || { echo "FAIL $f does not probe /livez"; exit 1; }
done
grep -q '\$url/livez' "$repo/deploy/wicket/cutover.sh" || { echo "FAIL cutover does not probe new mf at /livez"; exit 1; }
[ "$(grep -c '8470/healthz' "$repo/deploy/wicket/cutover.sh")" = 2 ] || { echo "FAIL cutover's old-forge probes changed"; exit 1; }
echo ok
