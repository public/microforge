#!/bin/sh
# Restore rehearsal from B2 (mf-7b2.8): sh deploy/wicket/rehearse/run.sh <mf binary>
# Restores the newest backup in the store into a throwaway box (its /workspace, no kept
# volume), then checks every repo's refs against its bundle, fsck, the audit chains, the token
# log, the tokens and package files, a clone over HTTP at main, and that each archived repository
# has both its marks and refuses a push. Read-only on the store.
# Needs a wicket operator (sg wicket-operators) and the vault secret backblaze-microforge.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
mf=${1:?usage: run.sh <mf binary built from this commit>}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/prog"
cp "$mf" "$dir/prog/mf"
cp "$here/rehearse.sh" "$here/../../restore.sh" "$dir/prog/"
# The box's [backup] from program/mf.toml, which is where the store is named.
sed -n '/^\[backup\]/,$p' "$here/../program/mf.toml" > "$dir/prog/b2.toml"
cp "$here/rehearse.yaml" "$dir/"
sg wicket-operators -c "wicket run --node local --workdir $dir $dir/rehearse.yaml"
