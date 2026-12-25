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
# The workflow that built this version: on main, mf records main before the merge in
# refs/mf/base/<sha> and runs that workflow's publish/sign on main, so the commit's own build.yml
# only takes effect on the next merge. Fetch that ref when the clone lacks it; fall back to the
# commit's own file when there is no record (older commits, root/first commits, or offline runs).
builder_workflow() {
  base=$(git -C "$repo" rev-parse --verify -q "refs/mf/base/$sha" 2>/dev/null || true)
  if [ -z "$base" ] && [ -n "${MF_URL:-}" ] && [ -n "${MF_TOKEN:-}" ]; then
    helper='!f() { test "$1" = get || exit 0; echo username=mf; echo "password=$MF_TOKEN"; }; f'
    if [ -n "${MF_CA_FILE:-}" ]; then
      GIT_TERMINAL_PROMPT=0 GIT_SSL_CAINFO="$MF_CA_FILE" git -C "$repo" -c credential.helper="$helper" fetch -q --no-tags origin "+refs/mf/base/$sha:refs/mf/base/$sha" 2>/dev/null || true
    else
      GIT_TERMINAL_PROMPT=0 git -C "$repo" -c credential.helper="$helper" fetch -q --no-tags origin "+refs/mf/base/$sha:refs/mf/base/$sha" 2>/dev/null || true
    fi
    base=$(git -C "$repo" rev-parse --verify -q "refs/mf/base/$sha" 2>/dev/null || true)
  fi
  git -C "$repo" show "${base:-$sha}:.mf/workflows/build.yml" 2>/dev/null
}
# Whether the workflow that built this version declares a sign for mf (in a publish block's
# `sign:` list, inline or as a list item). Older commits that predate signed builds have none, and
# keep deploying with just their sha256 as before; so does mf-smm's own merge, whose package was
# built by main's pre-merge unsigned workflow, while the next merge's is built and signed by the
# new workflow and requires its signature (mf-smm review).
signs_mf() {
  builder_workflow | awk '
    function has_mf(s, n,a,i) {
      gsub(/[][",]/, " ", s)
      n = split(s, a, /[[:space:]]+/)
      for (i = 1; i <= n; i++) if (a[i] == "mf" || a[i] ~ /\/mf$/) return 1
      return 0
    }
    /^[[:space:]]*sign[[:space:]]*:/ {
      in_sign = 1
      rest = $0
      sub(/^[^:]*:/, "", rest)
      if (has_mf(rest)) found = 1
      next
    }
    in_sign && /^[[:space:]]*-/ { if (has_mf($0)) found = 1; next }
    in_sign && /^[[:space:]]*[^[:space:]#]/ { in_sign = 0 }
    END { exit(found ? 0 : 1) }
  '
}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if ! get mf "$tmp/mf" || ! get mf.sha256 "$tmp/mf.sha256"; then
  echo "build: no CI build of mf for $sha yet (package mf-main, version $sha): main's build job publishes it once it passes" >&2
  exit 1
fi
if signs_mf; then
  if ! get mf.sig "$tmp/mf.sig"; then
    echo "build: no signed CI build of mf for $sha yet (package mf-main, version $sha, with mf.sig): main's build job publishes and signs it once it passes" >&2
    exit 1
  fi
  # The pinned public key is read from the same commit being verified (git show $sha:...), not
  # from a separately deployed checkout: this guards against an unsigned or tampered package, but
  # not against a commit that itself swaps the pin. Pin changes therefore need normal review (and
  # key rotations go through the server's [release] configuration/vault, with the pin updated in
  # the same reviewed change).
  # The claims must be this repository, main's ref, the mf-ci environment and exactly the commit
  # being built; another repo, ref, environment or commit is refused (the same rule as
  # src/release.rs). The verifier is the one from this same commit, like the pin above.
  git -C "$repo" show "$sha:deploy/release-signing.pub" > "$tmp/release-signing.pub"
  sh "$here/../verify-release.sh" "$tmp/release-signing.pub" "$tmp/mf" "$tmp/mf.sig" mf --claim-repo microforge --ref refs/heads/main --environment mf-ci --commit "$sha" || {
    echo "build: mf for $sha is not signed by the pinned release key" >&2; exit 1; }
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
