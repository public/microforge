#!/bin/sh
# Deploy microforge from the forge: build main's commit, install it, restart
# the service, and roll back if it does not come back healthy.
# Needs MF_TOKEN (an agent token can read). Only deploys a commit whose CI passed.
set -eu
FORGE=${MF_URL:-http://127.0.0.1:8470}
REPO=${MF_DEPLOY_REPO:-microforge}
BIN=${MF_BIN:-$HOME/.local/bin/mf}
: "${MF_TOKEN:?set MF_TOKEN}"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git -c credential.helper='!f() { test "$1" = get || exit 0; echo username=mf; echo "password=$MF_TOKEN"; }; f' \
  clone -q --branch main "$FORGE/git/$REPO.git" "$tmp/src"
sha=$(git -C "$tmp/src" rev-parse HEAD)

# main only moves to commits whose CI passed; check anyway before building.
if ! MF_URL=$FORGE "$BIN" -R "$REPO" ci wait main --timeout 5 >/dev/null; then
  echo "deploy: main $sha has no passing CI note; not deploying" >&2
  exit 1
fi

(cd "$tmp/src" && cargo build --release --locked --quiet)
cp "$BIN" "$BIN.prev"
install -m 755 "$tmp/src/target/release/mf" "$BIN.new" && mv "$BIN.new" "$BIN"
# Scripts the timers run, from the same commit as the binary.
SHARE=${MF_SHARE:-$HOME/.local/share/microforge}
mkdir -p "$SHARE"
install -m 755 "$tmp/src/deploy/backup.sh" "$tmp/src/deploy/restore.sh" "$SHARE/"
systemctl --user restart mf

healthy() {
  for _ in $(seq 1 20); do
    curl -fs "$FORGE/healthz" >/dev/null && return 0
    sleep 0.5
  done
  return 1
}
if healthy; then
  echo "deployed $sha"
else
  echo "deploy: mf did not come back; rolling back" >&2
  mv "$BIN.prev" "$BIN"
  systemctl --user restart mf
  healthy && echo "rolled back to the previous build" >&2
  exit 1
fi
