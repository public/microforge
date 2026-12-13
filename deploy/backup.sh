#!/bin/sh
# Back up MF_ROOT: one git bundle per repo (every ref: branches, CI and review
# notes, Beads' refs/dolt, the audit log), plus mf.db (tokens), mf.toml (ci.toml on older roots), the token
# audit log and the CI logs, in one
# dated tarball. Keeps the newest $MF_BACKUP_KEEP locally and copies each new
# one off the box with rsync when MF_BACKUP_DEST (user@host:dir) is set.
#
# The tarball is built in one tar pass and reads the CI logs, mf.toml and the
# other unchanged files where they are: a symlink beside the tarball's own
# entries, which tar follows (-h), so no copy of them is made at all (mf-2xh:
# 426 MB of logs were copied beside every tarball, on the same disk, only to be
# read back into it). What git and mf must make as the backup runs -- each
# repo's bundle, and mf.db's consistent copy -- is written beside the tarball
# and removed afterwards.
#
# Packages (MF_ROOT/packages: builds, releases) are not in the tarball: their
# files never change, so they go to MF_BACKUP_DEST/packages/ with one
# incremental rsync instead of a copy in every tarball. A deleted version stays
# there. Without MF_BACKUP_DEST they live only in MF_ROOT.
#
# LFS (mf-1l2.5): neither MF_ROOT/lfs/cache (a size-capped cache that refills on
# demand) nor the LFS objects themselves are here: their canonical copies are in
# the store [lfs.s3] names, its own bucket and key. What a restore needs is which
# repo holds which oid, and that is in mf.db, which goes below. So list what is
# taken, as here; never sweep MF_ROOT in.
set -eu
umask 077
ROOT=${MF_ROOT:-$HOME/.microforge}
OUT=${MF_BACKUP_DIR:-$HOME/.microforge-backups}
KEEP=${MF_BACKUP_KEEP:-14}
name=mf-backup-$(date -u +%Y%m%dT%H%M%SZ)

# The working directory is made beside the tarballs, on the same disk, not in $TMPDIR: in mf's box
# /tmp is a small tmpfs, which counts against the box's memory, and the repos no longer fit in it.
# Filling it crashed mf serve with SIGBUS, and since the backup is tried again every few minutes
# until one succeeds, mf restarted every few minutes (2026-12-09; no backup since Dec 5). It holds
# only what mf makes here (the bundles and mf.db's copy) and links to what tar reads in place.
mkdir -p "$OUT"
tmp=$(mktemp -d "$OUT/.backup-XXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/$name/repos"
for r in "$ROOT"/repos/*.git; do
  [ -d "$r" ] || continue
  repo=$(basename "$r" .git)
  if [ -n "$(git --git-dir="$r" for-each-ref --count=1)" ]; then
    git --git-dir="$r" bundle create -q "$tmp/$name/repos/$repo.bundle" --all
    git --git-dir="$r" bundle verify -q "$tmp/$name/repos/$repo.bundle" >/dev/null
  else
    : > "$tmp/$name/repos/$repo.empty"
  fi
done
# Read in place, as they are (tar -h follows these): the CI logs, and the small files nobody writes
# while a backup runs.
for f in users.toml mf.toml ci.toml audit.jsonl logs; do
  [ -e "$ROOT/$f" ] && ln -s "$ROOT/$f" "$tmp/$name/$f"
done
# mf.db carries the LFS records (which repo holds which oid), so a restore can
# serve an object whose bytes the LFS store still holds (mf-1l2.5).
# The server's database (tokens, mf-chb.1): a consistent copy, made by mf while it runs. MF is
# the mf binary (mf serve sets it for its own backups). A copy, not a link: the live file is being
# written.
if [ -e "$ROOT/mf.db" ]; then
  "${MF:?set MF to the mf binary: mf.db needs mf db snapshot}" db snapshot --root "$ROOT" "$tmp/$name/mf.db"
fi

# MF_BACKUP_FORMAT gzip or zstd; unset: zstd where it's installed, else gzip (a wicket box's image
# has no zstd, so a tarball meant for one is gzip). restore.sh takes either.
case "${MF_BACKUP_FORMAT:-}" in
  gzip) z=--gzip ext=tar.gz ;;
  zstd) z=--zstd ext=tar.zst ;;
  "") if command -v zstd >/dev/null 2>&1; then z=--zstd ext=tar.zst; else z=--gzip ext=tar.gz; fi ;;
  *) echo "backup: MF_BACKUP_FORMAT must be gzip or zstd" >&2; exit 2 ;;
esac
# -h: the links above are read as what they point at, so the tarball holds the files themselves.
tar -h $z -cf "$OUT/$name.$ext.part" -C "$tmp" "$name"
mv "$OUT/$name.$ext.part" "$OUT/$name.$ext"
ls -1 "$OUT"/mf-backup-*.tar.* | grep -v '\.part$' | sort | head -n -"$KEEP" | xargs -r rm -f
echo "$OUT/$name.$ext"

if [ -n "${MF_BACKUP_DEST:-}" ]; then
  ssh="ssh -i ${MF_BACKUP_KEY:-$HOME/.ssh/mf-backup} -o BatchMode=yes -o StrictHostKeyChecking=accept-new"
  rsync -a --partial -e "$ssh" "$OUT/$name.$ext" "$MF_BACKUP_DEST/"
  if [ -d "$ROOT/packages" ]; then
    rsync -a --partial --exclude=.uploads --exclude='*.json.tmp' -e "$ssh" "$ROOT/packages/" "$MF_BACKUP_DEST/packages/"
  fi
  echo "backup $name: local and $MF_BACKUP_DEST"
else
  echo "backup $name: local only ($OUT)"
fi
