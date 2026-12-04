#!/bin/sh
# Builds the CI image for web projects (mf-xxc): deploy/wicket/ci-web-image/build.sh [<tag>]
# Has wicket build the Dockerfile beside this file with the installation's agent image as BASE (for
# its wicket-entry and wicket-fwd). The default tag is microforge/ci-web:<date>-<main's short id>.
# Prints its digest, for program/mf.toml's [ci.profile.web] image and mf.yaml's zone.images. Needs a
# wicket operator who may build images (root); run with TMPDIR=/var/tmp, which wicketd can read.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
mf=$(git -C "$here" rev-parse --show-toplevel)
mfs=$(git -C "$mf" rev-parse --verify 'HEAD^{commit}')
tag=${1:-microforge/ci-web:$(date -u +%Y%m%d)-$(printf %s "$mfs" | cut -c1-8)}
ctx=$(mktemp -d)
trap 'rm -rf "$ctx"' EXIT
chmod 755 "$ctx"
umask 022
cp "$here/Dockerfile" "$ctx/"
wicket image --dir "$ctx" --tag "$tag"
echo "built $tag"
wicket image digest "$tag"
