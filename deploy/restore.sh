#!/bin/sh
# Restore a backup made by backup.sh into a new, empty MF_ROOT.
#   deploy/restore.sh [--key-fingerprint <64 hex>] [--unverified] <mf-backup-....tar.zst> <new-root> [<packages-dir>]
# <packages-dir> is a copy of MF_BACKUP_DEST/packages (builds, releases).
# Verifies <backup>.manifest (its signature with the pinned backup key, or the full 64-hex
# fingerprint given, the size and sha256 of the tarball beside it, and - if <packages-dir> is
# given - every package file under it) before extracting; --unverified restores a backup that
# has no manifest (local copies in MF_BACKUP_DIR have none).
# Then point mf serve at <new-root>. Refuses to touch a non-empty directory.
set -eu
umask 077
usage="usage: $0 [--key-fingerprint <64 hex>] [--unverified] <backup.tar.zst|.tar.gz> <new-root> [<packages-dir>]"
unverified= fp=
while [ $# -gt 0 ]; do
  case "$1" in
    --unverified) unverified=1; shift ;;
    --key-fingerprint) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; fp=$2; shift 2 ;;
    --) shift; break ;;
    -*) echo "restore: unknown option $1" >&2; echo "$usage" >&2; exit 2 ;;
    *) break ;;
  esac
done
[ $# -eq 2 ] || [ $# -eq 3 ] || { echo "$usage" >&2; exit 2; }
backup=$1 root=$2 packages=${3:-}
MF=${MF_BIN:-mf}
if [ -e "$root" ] && [ -n "$(ls -A "$root")" ]; then
  echo "restore: $root is not empty" >&2
  exit 1
fi
if [ -z "$unverified" ]; then
  manifest="$backup.manifest"
  if [ ! -f "$manifest" ]; then
    echo "restore: $backup has no manifest beside it ($manifest) to verify; pass --unverified to restore it anyway" >&2
    exit 1
  fi
  bdir=$(dirname "$backup")
  set -- --restore --dir "$bdir" --backup "$(basename "$backup")"
  [ -z "$packages" ] || set -- "$@" --packages-dir "$packages"
  [ -z "$fp" ] || set -- "$@" --key-fingerprint "$fp"
  "$MF" backup verify "$manifest" "$@" >/dev/null || {
    echo "restore: refusing $backup: its manifest did not verify" >&2; exit 1; }
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xf "$backup" -C "$tmp"   # zstd or gzip: tar tells them apart
src=$(echo "$tmp"/mf-backup-*)
mkdir -p "$root/repos" "$root/spool" "$root/logs"
for b in "$src"/repos/*.bundle; do
  [ -e "$b" ] || continue
  repo=$(basename "$b" .bundle)
  git -c init.defaultBranch=main clone -q --mirror "$b" "$root/repos/$repo.git"
  git --git-dir="$root/repos/$repo.git" remote remove origin 2>/dev/null
  # mf repos always serve main, even before main exists.
  git --git-dir="$root/repos/$repo.git" symbolic-ref HEAD refs/heads/main
  "$MF" hook install "$root/repos/$repo.git"
done
for e in "$src"/repos/*.empty; do
  [ -e "$e" ] || continue
  repo=$(basename "$e" .empty)
  git init -q --bare -b main "$root/repos/$repo.git"
  "$MF" hook install "$root/repos/$repo.git"
done
for f in users.toml mf.toml ci.toml audit.jsonl mf.db; do
  [ -e "$src/$f" ] && cp "$src/$f" "$root/$f"
done
[ ! -e "$root/mf.db" ] || chmod 600 "$root/mf.db"
[ -d "$src/logs" ] && cp -r "$src/logs/." "$root/logs/"
if [ -n "$packages" ]; then
  mkdir -p "$root/packages"
  cp -r "$packages/." "$root/packages/"
fi
echo "restored $(ls "$root/repos" | wc -l) repo(s) into $root"
