#!/bin/sh
# Deploy microforge from the forge: build main's commit, install it, restart
# the service, and roll back if it does not come back healthy.
# Needs MF_TOKEN, or MF_TOKEN_FILE naming a file that holds it (a reader token
# is enough). Only deploys a commit whose CI passed, and does nothing when that
# commit is the one deployed, so mf-deploy.timer can run it every few minutes.
set -eu
FORGE=${MF_URL:-http://127.0.0.1:8470}
REPO=${MF_DEPLOY_REPO:-microforge}
BIN=${MF_BIN:-$HOME/.local/bin/mf}
SHARE=${MF_SHARE:-$HOME/.local/share/microforge}
# The commit running now, for anyone to read (mf-deploy.timer's own check, and
# agents asking whether their merge is live).
DEPLOYED=${MF_DEPLOYED_FILE:-$SHARE/deployed}
if [ -z "${MF_TOKEN:-}" ] && [ -n "${MF_TOKEN_FILE:-}" ]; then
  MF_TOKEN=$(cat "$MF_TOKEN_FILE")
fi
: "${MF_TOKEN:?set MF_TOKEN or MF_TOKEN_FILE}"
export MF_TOKEN
helper='!f() { test "$1" = get || exit 0; echo username=mf; echo "password=$MF_TOKEN"; }; f'

main=$(git -c credential.helper="$helper" ls-remote "$FORGE/git/$REPO.git" refs/heads/main | cut -f1)
[ -n "$main" ] || { echo "deploy: the forge has no main for $REPO" >&2; exit 1; }
if [ -f "$DEPLOYED" ] && [ "$(cat "$DEPLOYED")" = "$main" ]; then
  exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git -c credential.helper="$helper" clone -q --branch main "$FORGE/git/$REPO.git" "$tmp/src"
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
mkdir -p "$SHARE"
install -m 755 "$tmp/src/deploy/backup.sh" "$tmp/src/deploy/restore.sh" "$tmp/src/deploy/deploy.sh" "$SHARE/"
# Tell the running mf this restart is a deploy's (mf-zow), so its successor doesn't report a crash.
# An mf from before that route answers 404, and that is only a line.
curl -fsS -X POST -H "Authorization: Bearer $MF_TOKEN" -H 'Content-Type: application/json' \
  -d "{\"commit\":\"$sha\"}" "$FORGE/api/serve/retiring" >/dev/null \
  || echo "deploy: the running mf wasn't told this restart is a deploy" >&2
systemctl --user restart mf

healthy() {
  for _ in $(seq 1 20); do
    if curl -fs "$FORGE/livez" >/dev/null 2>&1 || curl -fs "$FORGE/healthz" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  return 1
}
if healthy; then
  printf '%s\n' "$sha" > "$DEPLOYED.tmp" && chmod 644 "$DEPLOYED.tmp" && mv "$DEPLOYED.tmp" "$DEPLOYED"
  echo "deployed $sha"
else
  echo "deploy: mf did not come back; rolling back" >&2
  mv "$BIN.prev" "$BIN"
  systemctl --user restart mf
  healthy && echo "rolled back to the previous build" >&2
  exit 1
fi
