#!/bin/sh
# Builds the Beads server's wicket program (mf-7b2.6): deploy/wicket/beads/build.sh [<dolt binary>]
# Copies dolt (default: the agent's ~/.local/bin/dolt) beside beads-start in program/, beads.yaml's
# program.source, and prints the source digest to pin as program.digest.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dolt=${1:-$HOME/.local/bin/dolt}
install -m 0755 "$dolt" "$here/program/dolt"
"$here/program/dolt" version
if command -v wicket >/dev/null; then
  echo "pin it in beads.yaml as program.digest: $(sg wicket-operators -c "wicket program digest $here/program" 2>&1)"
fi
