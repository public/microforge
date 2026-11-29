#!/bin/sh
# Builds the workspace for mf-dev.yaml (mf-7b2.2): prepare.sh <dir> <issue>
# <dir> gets tools/ (a static mf and bd), the microforge skill, and AGENTS.md naming <issue>.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dir=${1:?usage: prepare.sh <dir> <issue>} issue=${2:?usage: prepare.sh <dir> <issue>}
mf=${MF_BIN:-$HOME/.local/share/microforge/wicket/current/program/mf}
bd=${BD_BIN:-$(command -v bd)}
mkdir -p "$dir/tools" "$dir/.claude/skills/microforge"
cp "$mf" "$dir/tools/mf"
cp "$bd" "$dir/tools/bd"
cp "$here/../../../skills/microforge/SKILL.md" "$dir/.claude/skills/microforge/SKILL.md"
# The repo's .beads/metadata.json points bd at the shared Beads server, which a box can't log in
# to yet (mf-7b2.6): the agent's checkout uses embedded Dolt, synced through mf, instead.
cp "$here/metadata.embedded.json" "$dir/tools/metadata.embedded.json"
sed "s/@ISSUE@/$issue/g" "$here/AGENTS.md" > "$dir/AGENTS.md"
echo "prepared $dir for $issue"
