#!/bin/sh
# Builds the Beads server's wicket program (mf-7b2.6):
#   deploy/wicket/beads/build.sh [<dolt binary> [<bd binary>]]
# With SCOTTY_SRC=<a git checkout of Bead Me Up, Scotty>, also the web UI (mf-ufy.2): tag
# v0.4.0 with scotty.patch (the Demo project hidden; Next.js 16.4.6, past 16.4.1's advisories),
# its dependencies from the lockfile (npm ci), built standalone into program/scotty. Needs node
# and npm on PATH; the box runs it on the agent image's node.
# Copies dolt (default: the agent's ~/.local/bin/dolt) and bd (default: the bd on PATH; the
# server reclaims stale claims with it, mf-tj0.5) beside beads-start in program/, beads.yaml's
# program.source, and prints the source digest to pin as program.digest.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dolt=${1:-$HOME/.local/bin/dolt}
bd=${2:-$(command -v bd)}
install -m 0755 "$dolt" "$here/program/dolt"
install -m 0755 "$bd" "$here/program/bd"
if [ -n "${SCOTTY_SRC:-}" ]; then
  w=$(mktemp -d "${TMPDIR:-$HOME/.cache/tmp}/scotty.XXXXXX")
  trap 'rm -rf "$w"' EXIT
  git -C "$SCOTTY_SRC" archive v0.4.0 | tar -x -C "$w"
  (cd "$w" && git apply "$here/scotty.patch" \
    && NEXT_TELEMETRY_DISABLED=1 npm ci --no-fund --no-audit >/dev/null \
    && NEXT_TELEMETRY_DISABLED=1 NEXT_STANDALONE=1 BUILD_NUMBER=v0.4.0 BUILD_SHA=mf-ufy.2 npx --offline next build >/dev/null)
  rm -rf "$here/program/scotty"
  cp -a "$w/.next/standalone" "$here/program/scotty"
  rm -rf "$here/program/scotty/node_modules/@11ty"
  mkdir -p "$here/program/scotty/.next"
  cp -a "$w/.next/static" "$here/program/scotty/.next/static"
  cp -a "$w/public" "$here/program/scotty/public"
  echo "scotty: $(du -sh "$here/program/scotty" | cut -f1) in program/scotty"
fi
# TLS (mf-7b2.26): the server's certificate and its CA (public), made by tls.sh.
for f in server.pem:tls-cert.pem ca.pem:tls-ca.pem; do
  [ -f "${BEADS_TLS_DIR:-$HOME/.config/beads/tls}/${f%%:*}" ] && install -m 0644 "${BEADS_TLS_DIR:-$HOME/.config/beads/tls}/${f%%:*}" "$here/program/${f##*:}"
done
"$here/program/dolt" version
"$here/program/bd" --version
if command -v wicket >/dev/null; then
  echo "pin it in beads.yaml as program.digest: $(sg wicket-operators -c "wicket program digest $here/program" 2>&1)"
fi
