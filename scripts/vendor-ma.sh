#!/bin/sh
# Copies ma, the design system, into assets/ma: exactly the files listed below, and
# removes what is there but no longer listed (assets/ma/VENDOR.md, which is ours, stays).
#
# usage: scripts/vendor-ma.sh <ma folder>
#        scripts/vendor-ma.sh --list    (the list, for scripts/ma-behind.sh)
#
# <ma folder> has ma in its own layout: a clone of ma at the commit to copy, or a package of it.
# Then write that commit in assets/ma/VENDOR.md and THIRD-PARTY-NOTICES.md.
set -eu

# What assets/ma copies from ma, as ma's docs/how-to/use-ma-in-an-app.md lists it: "<in ma> <in
# assets/ma>", a folder with its trailing slash, *.md for a folder's Markdown files only. Not
# core/checks.js: ma builds it, so a plain copy of ma doesn't have it. This is the only list.
list() {
  cat <<'LIST'
src/ma.css ma.css
src/styles/ styles/
src/fonts/ fonts/
docs/reference/ docs/reference/
docs/how-to/ docs/how-to/
docs/tutorials/ docs/tutorials/
docs/explanation/*.md docs/explanation/
skills/ skills/
LICENSE LICENSE
DESIGN.md DESIGN.md
LIST
}

[ $# -eq 1 ] || { echo "usage: $0 <ma folder>" >&2; exit 2; }
[ "$1" != --list ] || { list; exit 0; }
here=$(cd "$(dirname "$0")" && pwd)
dest=$here/../assets/ma
ma=$1
src=$(cd "$ma" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Every file to copy, "<in ma><tab><in assets/ma>", all of them found before anything is written.
set -f
list >"$work/list"
while read -r from to; do
  case $from in
    */) [ -d "$src/$from" ] || { echo "$0: $ma has no folder $from" >&2; exit 1; }
      (cd "$src/$from" && find . -type f) >"$work/in"
      [ -s "$work/in" ] || { echo "$0: $ma has no file in $from" >&2; exit 1; }
      while read -r f; do printf '%s\t%s\n' "$from${f#./}" "$to${f#./}"; done <"$work/in" ;;
    *'/*.md') (cd "$src/${from%/*}" && find . ! -name . -prune -type f -name '*.md') >"$work/md"
      [ -s "$work/md" ] || { echo "$0: $ma has no $from" >&2; exit 1; }
      while read -r f; do printf '%s\t%s\n' "${from%/*}/${f#./}" "$to${f#./}"; done <"$work/md" ;;
    *) [ -f "$src/$from" ] || { echo "$0: $ma has no file $from" >&2; exit 1; }
      printf '%s\t%s\n' "$from" "$to" ;;
  esac
done <"$work/list" >"$work/files"

# A clone is copied only as committed: not an edit, nor an editor's swap file, ignored or not.
# (A package of ma has no .git and is copied as it is.)
if [ -e "$src/.git" ]; then
  set --
  while read -r from _; do
    case $from in
      */) set -- "$@" ":(glob)$from**" ;;
      *) set -- "$@" ":(glob)$from" ;;
    esac
  done <"$work/list"
  git -C "$src" status --porcelain --untracked-files=all --ignored -- "$@" >"$work/dirty"
  [ ! -s "$work/dirty" ] || { echo "$0: $ma has listed files that are not as committed:" >&2; cat "$work/dirty" >&2; exit 1; }
fi

tab=$(printf '\t')
while IFS=$tab read -r from to; do
  mkdir -p "$(dirname "$dest/$to")"
  cp "$src/$from" "$dest/$to"
done <"$work/files"

{ cut -f2 "$work/files"; echo VENDOR.md; } | LC_ALL=C sort >"$work/listed"
(cd "$dest" && find . ! -type d | sed 's|^\./||' | LC_ALL=C sort) >"$work/there"
LC_ALL=C comm -13 "$work/listed" "$work/there" | while read -r f; do
  rm "$dest/$f"
  echo "removed $f: no longer listed"
done
find "$dest" -depth -type d -empty -exec rmdir {} \;
echo "copied $(wc -l <"$work/files") files of ma into assets/ma"
