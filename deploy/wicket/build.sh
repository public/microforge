#!/bin/sh
# Builds microforge's wicket image (mf-7b2.7) from one commit: deploy/wicket/build.sh [<commit>]
# (default: main, or HEAD outside a clone with one). Stages that commit's tree into the image
# directory's src/ (git archive, so nothing uncommitted goes in), then has wicket build it with the
# installation's agent image as BASE. Tags microforge/mf:<short commit> and microforge/mf:main.
# Run it as a wicket operator who may build images (root, or a passkey in the console).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
rev=${1:-$(git -C "$repo" rev-parse --verify -q main || git -C "$repo" rev-parse HEAD)}
sha=$(git -C "$repo" rev-parse "$rev^{commit}")
ctx=$(mktemp -d)
trap 'rm -rf "$ctx"' EXIT
cp "$here/image/Dockerfile" "$here/image/mf-start" "$ctx/"
mkdir "$ctx/src"
git -C "$repo" archive "$sha" | tar -x -C "$ctx/src"
tag="microforge/mf:$(printf %s "$sha" | cut -c1-12)"
wicket image --dir "$ctx" --tag "$tag"
wicket image --dir "$ctx" --tag microforge/mf:main
echo "built $tag (and microforge/mf:main) from $sha"
