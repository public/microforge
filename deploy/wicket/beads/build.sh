#!/bin/sh
# Builds the Beads server's wicket program (mf-7b2.6):
#   deploy/wicket/beads/build.sh [<dolt binary> [<bd binary>]]
# With SCOTTY_SRC=<a git checkout of Bead Me Up, Scotty>, also the web UI (mf-ufy.2): tag
# v0.4.0 with scotty.patch (the Demo project hidden; Next.js 16.4.6, past 16.4.1's advisories),
# its dependencies from the lockfile (npm ci), built standalone into program/scotty. Needs node
# and npm on PATH; the box runs it on the agent image's node.
# Puts dolt and bd (default: the bd on PATH; the server reclaims stale claims with it, mf-tj0.5)
# beside beads-start in program/, beads.yaml's program.source, and prints the source digest to pin
# as program.digest. dolt is the version dolt.lock pins (mf-j9wr: it is no longer in the repo),
# from mf's package `dolt` (fetch-dolt.sh; DOLT_ARCH picks the architecture, default this
# machine's), or from the file given, and either way only with dolt.lock's sha256: a wrong one stops
# the build before anything is copied.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bd=${2:-$(command -v bd)}
if [ -n "${1:-}" ]; then
  "$here/fetch-dolt.sh" ${DOLT_ARCH:+--arch "$DOLT_ARCH"} --from "$1" -o "$here/program/dolt"
else
  "$here/fetch-dolt.sh" ${DOLT_ARCH:+--arch "$DOLT_ARCH"} --mf -o "$here/program/dolt"
fi
install -m 0755 "$bd" "$here/program/bd"
# With B9S_SRC=<a git checkout of github.com/vanderheijden86/b9s>, the web UI b9s (Alex,
# 2026-12-05, in place of Scotty): tag v1.3.6 with b9s.patch (TLS to Dolt with a given CA, which
# stock b9s can't do), built static from its vendored modules into program/b9s. Needs Go 1.25 on
# PATH (GOTOOLCHAIN=local).
if [ -n "${B9S_SRC:-}" ]; then
  w=$(mktemp -d "${TMPDIR:-$HOME/.cache/tmp}/b9s.XXXXXX")
  git -C "$B9S_SRC" archive v1.3.6 | tar -x -C "$w"
  (cd "$w" && git apply "$here/b9s.patch" \
    && CGO_ENABLED=0 GOFLAGS=-mod=vendor GOTOOLCHAIN=local go build -trimpath -ldflags "-s -w" -o "$here/program/b9s" ./cmd/b9s)
  rm -rf "$w"
  echo "b9s: $("$here/program/b9s" --version | head -1) in program/b9s"
fi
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
