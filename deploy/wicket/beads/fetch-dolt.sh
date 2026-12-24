#!/bin/sh
# The Beads server's dolt, at the version and sha256 dolt.lock pins (mf-j9wr: the 126 MB binary
# left the repo).
#
#   fetch-dolt.sh [--arch amd64|arm64] [--from <file> | --github | --mf] -o <path>
#   fetch-dolt.sh [--arch amd64|arm64] --check <file>
#
# Where it comes from:
#   --mf (the default)  mf's package `dolt` <version> in repo microforge, file dolt-linux-<arch>
#                       (`mf package download`; MF_URL and a token as for any mf command).
#   --github            dolthub's release tarball, dolt-linux-<arch>.tar.gz, its bin/dolt (a
#                       machine without mf, e.g. a GitHub-hosted runner).
#   --from <file>       a dolt you already have: a backup's
#                       packages/microforge/dolt/<version>/dolt-linux-<arch>, ~/.local/bin/dolt.
# Whichever it is, the binary's sha256 must be dolt.lock's for that architecture, or nothing is
# written and it exits 1 saying so. --check only checks a file. --arch defaults to this machine's
# (uname -m). DOLT_LOCK names another lock file (tests).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
lock=${DOLT_LOCK:-$here/dolt.lock}
arch=
src=mf
from=
out=
check=
usage="usage: $0 [--arch amd64|arm64] [--from <file> | --github | --mf] -o <path> | --check <file>"
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; arch=$2; shift 2 ;;
    --from) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; src=file; from=$2; shift 2 ;;
    --github) src=github; shift ;;
    --mf) src=mf; shift ;;
    -o) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; out=$2; shift 2 ;;
    --check) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; check=$2; shift 2 ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
done
[ -n "$out" ] || [ -n "$check" ] || { echo "$usage" >&2; exit 2; }
if [ -z "$arch" ]; then
  case "$(uname -m)" in
    x86_64|amd64) arch=amd64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) echo "fetch-dolt: no dolt for this machine ($(uname -m)); pass --arch amd64 or arm64" >&2; exit 1 ;;
  esac
fi
case "$arch" in amd64|arm64) ;; *) echo "fetch-dolt: --arch is amd64 or arm64, not $arch" >&2; exit 2 ;; esac
[ -r "$lock" ] || { echo "fetch-dolt: no lock file $lock" >&2; exit 1; }
version=$(awk '$1 == "version" { print $2 }' "$lock")
want=$(awk -v a="$arch" '$1 == "sha256" && $2 == a { print $3 }' "$lock")
[ -n "$version" ] || { echo "fetch-dolt: $lock names no version" >&2; exit 1; }
printf '%s\n' "$want" | grep -qxE '[0-9a-f]{64}' || {
  echo "fetch-dolt: $lock pins no sha256 for linux-$arch (found '${want}')" >&2; exit 1; }

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
# verify <file> <where it came from>: exit 1, loudly, unless it is the pinned binary.
verify() {
  got=$(sha256 "$1")
  if [ "$got" != "$want" ]; then
    echo "fetch-dolt: WRONG SHA256 for dolt $version linux-$arch from $2: got $got, dolt.lock pins $want; refusing it" >&2
    return 1
  fi
}

if [ -n "$check" ]; then
  [ -f "$check" ] || { echo "fetch-dolt: no file $check" >&2; exit 1; }
  verify "$check" "$check" || exit 1
  echo "fetch-dolt: $check is dolt $version linux-$arch (sha256 $want)"
  exit 0
fi

dir=$(dirname "$out")
mkdir -p "$dir"
tmp=$(mktemp -d "$dir/.fetch-dolt.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
case "$src" in
  file)
    [ -f "$from" ] || { echo "fetch-dolt: no file $from" >&2; exit 1; }
    cp "$from" "$tmp/dolt"
    where=$from ;;
  github)
    url="https://github.com/dolthub/dolt/releases/download/v$version/dolt-linux-$arch.tar.gz"
    curl -fsSL "$url" -o "$tmp/dolt.tar.gz" || { echo "fetch-dolt: could not download $url" >&2; exit 1; }
    tar -xzf "$tmp/dolt.tar.gz" -C "$tmp" "dolt-linux-$arch/bin/dolt" || { echo "fetch-dolt: $url has no dolt-linux-$arch/bin/dolt" >&2; exit 1; }
    mv "$tmp/dolt-linux-$arch/bin/dolt" "$tmp/dolt"
    where=$url ;;
  mf)
    command -v "${MF:-mf}" >/dev/null 2>&1 || { echo "fetch-dolt: no mf on PATH (set MF=<path>, or use --github or --from <file>)" >&2; exit 1; }
    "${MF:-mf}" package download -R microforge dolt "$version" "dolt-linux-$arch" -o "$tmp/dolt" || {
      echo "fetch-dolt: mf package download -R microforge dolt $version dolt-linux-$arch failed" >&2; exit 1; }
    where="mf package dolt $version dolt-linux-$arch" ;;
esac
verify "$tmp/dolt" "$where" || exit 1
chmod 0755 "$tmp/dolt"
mv -f "$tmp/dolt" "$out"
echo "fetch-dolt: dolt $version linux-$arch (sha256 $want) from $where in $out"
