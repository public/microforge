#!/bin/sh
# Builds microforge's wicket program (mf-7b2.7) for one commit: deploy/wicket/build.sh [<commit>]
# (default: main, or HEAD outside a clone with one), into program/ beside this file, next to
# mf-start. That directory is mf.yaml's program.source: no image build, no root. Prints the source
# digest to pin as program.digest.
#
# mf itself isn't built here. mf's CI builds it on main (.mf/workflows/build.yml) in the CI image,
# which is built from wicket's agent image, the image mf's box runs on, so it links against that
# glibc; the host's is newer, and a binary built here wouldn't start in the box. This downloads
# the build CI published for the commit (package mf-main, version <commit>) and checks its sha256.
#
# Needs MF_URL and MF_TOKEN (deploy.sh exports them), MF_CA_FILE for a private certificate, curl,
# and the clone's origin pointing at the forge (its repo name is the package's repo).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
rev=${1:-$(git -C "$repo" rev-parse --verify -q main || git -C "$repo" rev-parse HEAD)}
sha=$(git -C "$repo" rev-parse "$rev^{commit}")
: "${MF_URL:?set MF_URL to the forge}" "${MF_TOKEN:?set MF_TOKEN}"
name=$(git -C "$repo" remote get-url origin | sed 's|/*$||; s|.*/||; s|\.git$||')
[ -n "$name" ] || { echo "build: can't tell the repo from the clone's origin" >&2; exit 1; }
get() {
  url=$MF_URL/api/repos/$name/packages/mf-main/$sha/$1
  if [ -n "${MF_CA_FILE:-}" ]; then
    curl -sSf --cacert "$MF_CA_FILE" -H "Authorization: Bearer $MF_TOKEN" -o "$2" "$url"
  else
    curl -sSf -H "Authorization: Bearer $MF_TOKEN" -o "$2" "$url"
  fi
}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if ! get mf "$tmp/mf" || ! get mf.sha256 "$tmp/mf.sha256"; then
  echo "build: no CI build of mf for $sha yet (package mf-main, version $sha): main's build job publishes it once it passes" >&2
  exit 1
fi
(cd "$tmp" && sha256sum -c --quiet mf.sha256) || { echo "build: mf for $sha doesn't match its sha256" >&2; exit 1; }
mkdir -p "$here/program"
install -m 0755 "$tmp/mf" "$here/program/mf"
# mf's [backup] runs the same backup.sh as a host does, from the same commit.
git -C "$repo" show "$sha:deploy/backup.sh" > "$here/program/backup.sh"
printf '%s\n' "$sha" > "$here/program/COMMIT"
"$here/program/mf" --version
echo "fetched program/mf for $sha ($(cut -c1-12 "$tmp/mf.sha256"))"
if command -v wicket >/dev/null; then
  echo "pin it in mf.yaml as program.digest: $(wicket program digest "$here/program" 2>&1)"
fi
