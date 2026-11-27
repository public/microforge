#!/bin/sh
# Back up MF_ROOT: one git bundle per repo (every ref: branches, CI and review
# notes, Beads' refs/dolt), plus users.toml, ci.toml and the CI logs, in one
# dated tarball. Keeps the newest $MF_BACKUP_KEEP locally and copies each new
# one off the box with rsync when MF_BACKUP_DEST (user@host:dir) is set.
set -eu
umask 077
ROOT=${MF_ROOT:-$HOME/.microforge}
OUT=${MF_BACKUP_DIR:-$HOME/.microforge-backups}
KEEP=${MF_BACKUP_KEEP:-14}
name=mf-backup-$(date -u +%Y%m%dT%H%M%SZ)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/$name/repos" "$OUT"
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
for f in users.toml ci.toml; do
  [ -e "$ROOT/$f" ] && cp "$ROOT/$f" "$tmp/$name/"
done
[ -d "$ROOT/logs" ] && cp -r "$ROOT/logs" "$tmp/$name/logs"

tar --zstd -cf "$OUT/$name.tar.zst.part" -C "$tmp" "$name"
mv "$OUT/$name.tar.zst.part" "$OUT/$name.tar.zst"
ls -1 "$OUT"/mf-backup-*.tar.zst | sort | head -n -"$KEEP" | xargs -r rm -f

if [ -n "${MF_BACKUP_DEST:-}" ]; then
  rsync -a --partial \
    -e "ssh -i ${MF_BACKUP_KEY:-$HOME/.ssh/mf-backup} -o BatchMode=yes -o StrictHostKeyChecking=accept-new" \
    "$OUT/$name.tar.zst" "$MF_BACKUP_DEST/"
  echo "backup $name: local and $MF_BACKUP_DEST"
else
  echo "backup $name: local only ($OUT)"
fi
