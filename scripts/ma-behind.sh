#!/bin/sh
# Says how far assets/ma is behind ma's main: "N commits, M of them in files we copy". A note, not
# a check that can fail: it exits 0 whatever it finds, also when ma can't be read.
#
# usage: scripts/ma-behind.sh [<ma's URL>]   (default: ma.git beside this clone's origin)
set -u
here=$(cd "$(dirname "$0")" && pwd)
root=$here/..
# A URL may carry a password or token before its host. No line we print shows it, ours or git's.
unknown() {
  printf '%s\n' "ma: NOT CHECKED, how far assets/ma is behind is unknown: $1" | sed 's|\([A-Za-z][A-Za-z0-9+.-]*://\)[^/ ]*@|\1|g'
  exit 0
}
ours=$(grep -oE '\b[0-9a-f]{40}\b' "$root/assets/ma/VENDOR.md" | head -n 1)
[ -n "$ours" ] || unknown "assets/ma/VENDOR.md names no commit"
url=${1:-}
if [ -z "$url" ]; then
  origin=$(git -C "$root" remote get-url origin 2>/dev/null) || unknown "this clone has no origin; give ma's URL"
  url=$(printf '%s\n' "$origin" | sed 's|[^/:]*$|ma.git|')
fi
work=$(mktemp -d) || unknown "no scratch folder"
trap 'rm -rf "$work"' EXIT
# The clone is ma's history alone, apart from this repository; it signs in as this one does.
helper=$(git -C "$root" config --get-urlmatch credential.helper "$url" 2>/dev/null)
GIT_TERMINAL_PROMPT=0 git ${helper:+-c "credential.helper=$helper"} clone -q --bare --single-branch --branch main "$url" "$work/ma" 2>"$work/err" \
  || unknown "can't read $url: $(tail -n 1 "$work/err")"
git -C "$work/ma" cat-file -e "$ours^{commit}" 2>/dev/null || unknown "$url's main has no commit $ours"
short=$(printf '%.8s' "$ours")
main=$(git -C "$work/ma" rev-parse main) || unknown "git rev-parse failed"
if [ "$main" = "$ours" ]; then
  echo "ma: up to date: assets/ma ($short) is ma's main"
  exit 0
fi
# A copy that main doesn't lead to (an older clone of ma, or a rewritten main) can't be counted.
git -C "$work/ma" merge-base --is-ancestor "$ours" main 2>/dev/null \
  || unknown "our commit $short is not in the history of $url's main: that ma is older than our copy, or has parted from it"
set -f
paths=
list=$(sh "$here/vendor-ma.sh" --list) || unknown "scripts/vendor-ma.sh gives no list"
while read -r from _; do
  case $from in
    */) paths="$paths :(glob)${from}**" ;;
    *) paths="$paths :(glob)$from" ;;
  esac
done <<LIST
$list
LIST
all=$(git -C "$work/ma" rev-list --count "$ours..main") || unknown "git rev-list failed"
# shellcheck disable=SC2086
ours_too=$(git -C "$work/ma" rev-list --count "$ours..main" -- $paths) || unknown "git rev-list failed"
commits=commits
[ "$all" -ne 1 ] || commits=commit
echo "ma: assets/ma ($short) is behind ma's main: $all $commits, $ours_too of them in files we copy"
