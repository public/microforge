#!/bin/sh
# Restore a backup made by backup.sh into a new, empty MF_ROOT.
#   deploy/restore.sh [--key-fingerprint <64 hex>] [--unverified] <mf-backup-....tar.zst> <new-root> [<packages-dir>]
# <packages-dir> is a copy of MF_BACKUP_DEST/packages (builds, releases).
# Verifies <backup>.manifest (its signature with the pinned backup key, or the full 64-hex
# fingerprint given, the size and sha256 of the tarball beside it, its base chain's manifests and
# tarballs, and - if <packages-dir> is given - every package file under it) before extracting;
# applies the chain oldest first and sets refs from each layer's repos/<repo>.refs. It unpacks
# zstd tarballs with mf (which decompresses zstd itself, so no zstd(1) is needed) and gzip/plain
# tarballs with tar. The newest layer's
# Beads database dumps (beads/<repo>.sql.gz, mf-8i1.1) are copied to <new-root>/beads for
# deploy/restore-beads.sh; CI logs fetched beside the tarball (logs/ in the fetched directory,
# mf-o1a) are copied to <new-root>/logs when present. Restore works without logs or with only
# some: verify counts missing logs (naming up to ten when some are present) as missing, not an
# error, and restore prints that check result. For a manifest backup only plain logs whose signed
# object F.zst is beside them are copied, so leftovers of an interrupted fetch are left out.
# --unverified restores one backup that has no manifest and no chain (a local full copy).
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
  if ! verify_out=$("$MF" backup verify "$manifest" "$@"); then
    echo "restore: refusing $backup: its manifest did not verify" >&2
    exit 1
  fi
  printf '%s\n' "$verify_out"
  if [ -n "$fp" ]; then
    layers=$("$MF" backup chain "$manifest" --dir "$bdir" --key-fingerprint "$fp") || {
      echo "restore: could not read the backup chain for $backup" >&2; exit 1; }
  else
    layers=$("$MF" backup chain "$manifest" --dir "$bdir") || {
      echo "restore: could not read the backup chain for $backup" >&2; exit 1; }
  fi
else
  bdir=$(dirname "$backup")
  layers=$(basename "$backup")
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# The repositories are built under a name mf doesn't serve, and get theirs once the archived ones are
# marked and mf.db is in place: a restore that stops before that leaves none to serve.
repos="$root/.repos-restoring"
mkdir -p "$repos" "$root/spool" "$root/logs"
last_src=
# Apply the chain oldest first: a full backup (its weekly full), then each daily incremental on
# the previous one. Every layer's repos/<repo>.refs sets that repo's refs exactly, so deletions
# and forced updates land too. Each layer is extracted, applied and removed before the next one.
for layer in $layers; do
  [ -z "$last_src" ] || rm -rf "$(dirname "$last_src")"
  ldir=$(mktemp -d "$tmp/layer-XXXXXX")
  case "$layer" in
    *.tar.zst)
      # mf decompresses zstd itself: a wicket box (and a host without zstd) has no zstd(1).
      "$MF" backup unpack "$bdir/$layer" "$ldir" >/dev/null || {
        echo "restore: could not unpack $layer" >&2; exit 1; }
      ;;
    *.tar.gz) tar -xzf "$bdir/$layer" -C "$ldir" ;;
    *) tar -xf "$bdir/$layer" -C "$ldir" ;;
  esac
  src=$(echo "$ldir"/mf-backup-*)
  [ -d "$src" ] || { echo "restore: $layer did not hold a backup directory" >&2; exit 1; }
  for b in "$src"/repos/*.bundle; do
    [ -f "$b" ] || continue
    case "$b" in *.inc.bundle) continue ;; esac
    repo=$(basename "$b" .bundle)
    rm -rf "$repos/$repo.git"
    git -c init.defaultBranch=main clone -q --mirror "$b" "$repos/$repo.git"
    git --git-dir="$repos/$repo.git" remote remove origin 2>/dev/null || true
    # mf repos always serve main, even before main exists.
    git --git-dir="$repos/$repo.git" symbolic-ref HEAD refs/heads/main
    "$MF" hook install "$repos/$repo.git"
  done
  for b in "$src"/repos/*.inc.bundle; do
    [ -f "$b" ] || continue
    repo=$(basename "$b" .inc.bundle)
    rd="$repos/$repo.git"
    if [ ! -d "$rd" ]; then
      git init -q --bare -b main "$rd"
      "$MF" hook install "$rd"
    fi
    git --git-dir="$rd" bundle verify -q "$b" >/dev/null || {
      echo "restore: chain broken: $b needs objects from a missing or different base backup" >&2; exit 1; }
    git --git-dir="$rd" fetch -q "$b" '+refs/*:refs/*' || {
      echo "restore: fetching incremental bundle $b failed" >&2; exit 1; }
  done
  for e in "$src"/repos/*.empty; do
    [ -f "$e" ] || continue
    repo=$(basename "$e" .empty)
    rd="$repos/$repo.git"
    if [ ! -d "$rd" ]; then
      git init -q --bare -b main "$rd"
      "$MF" hook install "$rd"
    fi
  done
  for rf in "$src"/repos/*.refs; do
    [ -f "$rf" ] || continue
    repo=$(basename "$rf" .refs)
    rd="$repos/$repo.git"
    if [ ! -d "$rd" ]; then
      git init -q --bare -b main "$rd"
      "$MF" hook install "$rd"
    fi
    git --git-dir="$rd" for-each-ref --format='%(refname)' > "$ldir/refs-now"
    while IFS= read -r r; do
      [ -n "$r" ] || continue
      if ! awk -v r="$r" '$2 == r { ok=1 } END { exit !ok }' "$rf"; then
        git --git-dir="$rd" update-ref -d "$r"
      fi
    done < "$ldir/refs-now"
    while IFS=' ' read -r oid r; do
      [ -n "${oid:-}" ] || continue
      [ -n "${r:-}" ] || continue
      if ! git --git-dir="$rd" cat-file -e "$oid" 2>/dev/null; then
        case "$r" in
          refs/mf/queue/*)
            echo "restore: warning: skipping $r ($oid) in $repo: its object is not in the restored repo (ephemeral queue candidate)" >&2
            git --git-dir="$rd" update-ref -d "$r" 2>/dev/null || true
            continue ;;
          *)
            echo "restore: layer $layer sets $r to $oid in $repo, but that object is not in the restored repo" >&2
            exit 1 ;;
        esac
      fi
      git --git-dir="$rd" update-ref --no-deref "$r" "$oid" || {
        echo "restore: layer $layer sets $r to $oid in $repo, but that object is not in the restored repo" >&2; exit 1; }
    done < "$rf"
    git --git-dir="$rd" symbolic-ref HEAD refs/heads/main
    git --git-dir="$rd" fsck --no-dangling --no-progress >/dev/null
  done
  # A repo deleted between the full and a daily is not resurrected from the full's bundle: every
  # new-format layer lists .refs for each repo alive at that backup. Legacy backups have no .refs
  # at all, so only remove repos when this layer has the new listing format.
  has_refs=
  for rf in "$src"/repos/*.refs; do
    if [ -f "$rf" ]; then has_refs=1; break; fi
  done
  if [ -n "$has_refs" ]; then
    for rd in "$repos"/*.git; do
      [ -d "$rd" ] || continue
      repo=$(basename "$rd" .git)
      [ -f "$src/repos/$repo.refs" ] || rm -rf "$rd"
    done
  fi
  last_src=$src
done
src=$last_src
# An archived repository's own mark (the other is its row in mf.db): only what the newest layer says.
for m in "$src"/repos/*.archived.json; do
  [ -f "$m" ] || continue
  repo=$(basename "$m" .archived.json)
  cp "$m" "$repos/$repo.git/mf-archived.json" || {
    echo "restore: could not mark $repo as an archived repository, so no repository is put in place" >&2; exit 1; }
done
for f in users.toml mf.toml ci.toml audit.jsonl mf.db; do
  [ -e "$src/$f" ] && cp "$src/$f" "$root/$f"
done
[ ! -e "$root/mf.db" ] || chmod 600 "$root/mf.db"
mv "$repos" "$root/repos"
[ -d "$src/logs" ] && cp -r "$src/logs/." "$root/logs/"
# mf-serve backups keep CI logs out of the tarball: mf backup fetch brings them beside it, both
# the signed zstd objects (logs/**.zst) and their decompressed copies; restore the plain files.
if [ -d "$bdir/logs" ]; then
  if [ -n "$unverified" ]; then
    # --unverified has no manifest to say which files are backup logs: copy logs as before.
    cp -r "$bdir/logs/." "$root/logs/"
  else
    # For a manifest backup copy a file F only when its signed object F.zst is beside it. That
    # restores the plain logs and a real artifact named foo.zst (whose object is foo.zst.zst),
    # and leaves out leftovers of a fetch killed mid-way: *.part, *.unzst.part, and an object
    # whose plain copy never landed.
    find "$bdir/logs" -type f | while IFS= read -r f; do
      [ -f "$f.zst" ] || continue
      rel=${f#"$bdir/logs/"}
      mkdir -p "$root/logs/$(dirname "$rel")"
      cp "$f" "$root/logs/$rel"
    done
  fi
  # Keep only the plain logs: a zstd object whose plain copy is beside it is removed (a real
  # artifact ending .zst has no plain sibling named without .zst and stays).
  find "$root/logs" -type f -name '*.zst' | while IFS= read -r z; do
    p=${z%.zst}
    if [ -f "$p" ]; then rm -f "$z"; fi
  done
fi
if [ -d "$src/beads" ]; then
  mkdir -p "$root/beads"
  cp -r "$src/beads/." "$root/beads/"
fi
# A store with no packages leaves no packages/ to copy. A verified restore has already checked the
# files under it against the manifest; --unverified has nothing to check, so a mistyped path fails.
if [ -n "$packages" ] && { [ -d "$packages" ] || [ -n "$unverified" ]; }; then
  mkdir -p "$root/packages"
  cp -r "$packages/." "$root/packages/"
fi
echo "restored $(ls "$root/repos" | wc -l) repo(s) into $root"
