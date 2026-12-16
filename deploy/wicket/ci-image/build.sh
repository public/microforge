#!/bin/sh
# Builds microforge's CI image (mf-7b2.13): deploy/wicket/ci-image/build.sh <wicket clone> [<tag>]
# Stages main of this repo and of the given wicket clone (git archive: committed files only) under
# src/, then has wicket build the Dockerfile beside this file with the installation's agent image
# as BASE. The default tag is microforge/ci:<date>-<both mains' short ids>. Prints its digest, for
# program/mf.toml's [ci] image and mf.yaml's zone.images. Needs a wicket operator who may build images (root).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
mf=$(git -C "$here" rev-parse --show-toplevel)
wk=${1:?usage: build.sh <wicket clone> [<tag>]}
mfs=$(git -C "$mf" rev-parse --verify 'main^{commit}')
wks=$(git -C "$wk" rev-parse --verify 'main^{commit}')
tag=${2:-microforge/ci:$(date -u +%Y%m%d)-$(printf %s "$mfs" | cut -c1-8)-$(printf %s "$wks" | cut -c1-8)}
ctx=$(mktemp -d)
trap 'rm -rf "$ctx"' EXIT
# wicketd reads the directory as its own user (wicket): let it in. It holds only committed source.
chmod 755 "$ctx"
umask 022
cp "$here/Dockerfile" "$here/advisory-db-date" "$here/pin-advisory-db.sh" "$ctx/"
mkdir -p "$ctx/src/microforge" "$ctx/src/wicket"
git -C "$mf" archive "$mfs" | tar -x -C "$ctx/src/microforge"
git -C "$wk" archive "$wks" | tar -x -C "$ctx/src/wicket"
wicket image --dir "$ctx" --tag "$tag"
echo "built $tag (microforge $mfs, wicket $wks)"
wicket image digest "$tag"
