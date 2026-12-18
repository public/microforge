#!/bin/sh
# Back up MF_ROOT: one git bundle per repo (every ref: branches, CI and review
# notes, Beads' refs/dolt, the audit log) and each repo's exact refs listing, plus mf.db (tokens),
# mf.toml (ci.toml on older roots), the token audit log, the CI logs (unless MF_BACKUP_LOGS=0:
# mf serve uploads each log once as its own zstd object) and each Beads database's
# newest logical dump (beads/<repo>.sql.gz, mf-8i1.1), in one dated tarball.
# Default is a full bundle; mf serve passes MF_BACKUP_FULL=0 and MF_BACKUP_BASE_DIR (the previous
# successful backup's refs listings) for a daily incremental bundle relative to that backup.
# mf serve passes MF_BACKUP_LOGS=0 (it uploads each finished CI log once, zstd-compressed, under
# logs/ in the store) and MF_BACKUP_FORMAT=tar (it compresses the tarball with zstd in-process,
# since a wicket box has no zstd).
# Keeps the newest $MF_BACKUP_KEEP locally and copies each new one off the box with rsync when
# MF_BACKUP_DEST (user@host:dir) is set.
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
# Repo bundles: mf passes MF_BACKUP_FULL=1 for a weekly full backup, and for a daily backup
# MF_BACKUP_BASE_DIR (the previous successful backup's refs listings) so each repo gets an
# incremental bundle relative to that backup. Every backup writes each repo's exact refs listing
# beside its bundle (`repos/<repo>.refs`): a daily may only delete a branch or move a ref, which a
# bundle cannot express, so restore sets every ref from that listing. Without mf's env, backup.sh
# makes a full bundle set, as before.
full=${MF_BACKUP_FULL:-1}
base_dir=${MF_BACKUP_BASE_DIR:-}
refs_out=${MF_BACKUP_REFS_OUT:-}
mkdir -p "$tmp/$name/repos"
scratch="$tmp/.scratch"
mkdir -p "$scratch"
[ -z "$refs_out" ] || mkdir -p "$refs_out/repos"

# The objects carried by the bundle's advertised heads and the base backup's refs, computed once
# per repo (a sorted oid file) only when a ref is neither advertised nor unchanged from the base
# (a live server moved or created one between making the bundle and listing refs).
write_carried() {
  r=$1 heads=$2 base=$3 out=$4
  tips="$scratch/tips.ok"
  : > "$tips"
  for list in "$heads" "$base"; do
    [ -n "$list" ] && [ -f "$list" ] || continue
    while read -r tip rest; do
      [ -n "$tip" ] || continue
      t=$(git --git-dir="$r" cat-file -t "$tip" 2>/dev/null) || continue
      case "$t" in commit|tag) printf '%s\n' "$tip" >> "$tips" ;; esac
    done < "$list"
  done
  if [ -s "$tips" ]; then
    git --git-dir="$r" rev-list --objects --stdin < "$tips" 2>/dev/null |
      awk '{ print $1 }' | sort -u > "$out"
  else
    : > "$out"
  fi
}
for r in "$ROOT"/repos/*.git; do
  [ -d "$r" ] || continue
  repo=$(basename "$r" .git)
  refs="$tmp/$name/repos/$repo.refs"
  if [ -n "$base_dir" ]; then base="$base_dir/repos/$repo.refs"; else base=; fi
  if [ -z "$(git --git-dir="$r" for-each-ref --format='%(objectname)' | head -n 1)" ]; then
    : > "$tmp/$name/repos/$repo.empty"
    : > "$refs"
    [ -z "$refs_out" ] || cp "$refs" "$refs_out/repos/$repo.refs"
    continue
  fi
  # Make the bundle before the refs listing: the listing must only name objects the bundle (or its
  # base chain) carries, never a candidate ref created and deleted while the bundle was made.
  heads="$scratch/$repo.heads"
  : > "$heads"
  if [ "$full" = 1 ]; then
    bundle="$tmp/$name/repos/$repo.bundle"
    if ! git --git-dir="$r" bundle create -q "$bundle" --all; then
      if [ -z "$(git --git-dir="$r" for-each-ref --format='%(objectname)' | head -n 1)" ]; then
        rm -f "$bundle"
        : > "$tmp/$name/repos/$repo.empty"
        : > "$refs"
        [ -z "$refs_out" ] || cp "$refs" "$refs_out/repos/$repo.refs"
        continue
      fi
      echo "backup: $repo: bundling failed" >&2
      exit 1
    fi
    git --git-dir="$r" bundle verify -q "$bundle" >/dev/null
    git --git-dir="$r" bundle list-heads "$bundle" | awk '$2 != "HEAD" { print $1, $2 }' > "$heads"
  else
    # Positive: every current ref (`--all`). Negative: every ref of the base backup whose commit
    # is still in this repo (cat-file -e filters a pruned or missing one, which can't be a prereq).
    set -- --all
    if [ -n "$base" ] && [ -f "$base" ]; then
      while read -r oid rest; do
        [ -n "$oid" ] || continue
        if git --git-dir="$r" cat-file -e "$oid^{commit}" 2>/dev/null; then
          set -- "$@" "^$oid"
        fi
      done < "$base"
    fi
    # Unchanged refs or a deletion need no bundle objects: the refs listing restores them.
    inc="$tmp/$name/repos/$repo.inc.bundle"
    if [ -n "$(git --git-dir="$r" rev-list --objects "$@" 2>/dev/null | head -n 1)" ]; then
      git --git-dir="$r" bundle create -q "$inc" "$@"
      git --git-dir="$r" bundle verify -q "$inc" >/dev/null
      git --git-dir="$r" bundle list-heads "$inc" | awk '$2 != "HEAD" { print $1, $2 }' > "$heads"
    fi
  fi
  now="$scratch/$repo.now"
  git --git-dir="$r" for-each-ref --format='%(objectname) %(refname)' > "$now"
  : > "$refs"
  while IFS=' ' read -r oid ref; do
    [ -n "$oid" ] || continue
    [ -n "$ref" ] || continue
    # A ref the bundle advertised is carried at the bundle's own oid, even if it moved after.
    boid=$(awk -v r="$ref" '$2 == r { print $1; exit }' "$heads")
    if [ -n "$boid" ]; then
      printf '%s %s\n' "$boid" "$ref" >> "$refs"
      continue
    fi
    # Unchanged from the base listing: carried by the base chain.
    base_oid=""
    if [ -n "$base" ] && [ -f "$base" ]; then
      base_oid=$(awk -v r="$ref" '$2 == r { print $1; exit }' "$base")
    fi
    if [ -n "$base_oid" ] && [ "$base_oid" = "$oid" ]; then
      printf '%s %s\n' "$oid" "$ref" >> "$refs"
      continue
    fi
    # A ref created or moved during the backup may still point at a carried object (an ancestor
    # or another branch's object); keep it only then, and warn when leaving one out.
    carried="$scratch/$repo.carried"
    if [ ! -f "$carried" ]; then
      write_carried "$r" "$heads" "$base" "$carried"
    fi
    if grep -qxF "$oid" "$carried"; then
      printf '%s %s\n' "$oid" "$ref" >> "$refs"
    else
      echo "backup: $repo: leaving out $ref ($oid): its object is not in this backup's bundle or base" >&2
    fi
  done < "$now"
  [ -z "$refs_out" ] || cp "$refs" "$refs_out/repos/$repo.refs"
done
# Read in place, as they are (tar -h follows these): the CI logs, the Beads dumps and the small
# files nobody writes while a backup runs. mf serve leaves the logs out (MF_BACKUP_LOGS=0): it
# uploads each finished log once as its own zstd object in the store.
for f in users.toml mf.toml ci.toml audit.jsonl beads; do
  [ -e "$ROOT/$f" ] && ln -s "$ROOT/$f" "$tmp/$name/$f"
done
if [ "${MF_BACKUP_LOGS:-1}" != 0 ] && [ -e "$ROOT/logs" ]; then
  ln -s "$ROOT/logs" "$tmp/$name/logs"
fi
# mf.db carries the LFS records (which repo holds which oid), so a restore can
# serve an object whose bytes the LFS store still holds (mf-1l2.5).
# The server's database (tokens, mf-chb.1): a consistent copy, made by mf while it runs. MF is
# the mf binary (mf serve sets it for its own backups). A copy, not a link: the live file is being
# written.
if [ -e "$ROOT/mf.db" ]; then
  "${MF:?set MF to the mf binary: mf.db needs mf db snapshot}" db snapshot --root "$ROOT" "$tmp/$name/mf.db"
fi

# MF_BACKUP_FORMAT tar, gzip or zstd; unset: zstd where it's installed, else gzip (a wicket box's
# image has no zstd). mf serve asks for tar and compresses the tarball with zstd in-process;
# restore.sh takes any format (mf unpack decompresses zstd without needing zstd(1)).
case "${MF_BACKUP_FORMAT:-}" in
  tar) z= ext=tar ;;
  gzip) z=--gzip ext=tar.gz ;;
  zstd) z=--zstd ext=tar.zst ;;
  "") if command -v zstd >/dev/null 2>&1; then z=--zstd ext=tar.zst; else z=--gzip ext=tar.gz; fi ;;
  *) echo "backup: MF_BACKUP_FORMAT must be tar, gzip or zstd" >&2; exit 2 ;;
esac
# -h: the links above are read as what they point at, so the tarball holds the files themselves.
tar -h $z -cf "$OUT/$name.$ext.part" -C "$tmp" "$name"
mv "$OUT/$name.$ext.part" "$OUT/$name.$ext"
ls -1 "$OUT"/mf-backup-*.tar* | grep -v '\.part$' | sort | head -n -"$KEEP" | xargs -r rm -f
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
