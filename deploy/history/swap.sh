#!/bin/sh
# The history swap (mf-eh3u.1), run once on home1 with mf STOPPED:
#     sh swap.sh <data root> <mf binary> <work dir on the same volume> <branches file>
# The old repo is moved whole to <root>/archive/microforge-old.git (outside repos/: mf works on every
# directory there), read-only. rewrite.py makes the clean repo from a pruned copy (main, tags and the
# listed branches). microforge's rows about old commits are deleted from mf.db (its queued runs included);
# nothing is translated. Before it: `mf ci drain --for 7200`, wait until `mf ci drain --wait N` says nothing
# runs, stop mf. After it: start mf (it starts undrained: other repos' queued runs go on).
# Run it as the user that owns repos/microforge.git and mf.db (sudo -u <owner> sh swap.sh ...): that user
# must be able to read the mf binary, this script and rewrite.py, and write the root and the work dir.
# Stops at the first failure. From step d on the way back is `sh swap.sh --way-back <root>` (mf stopped): it
# looks at what exists and undoes only that, so it is right after a stop at any line, kill -9 included.
# Until step c nothing live is touched.
set -eu
[ "${1:-}" != --way-back ] || { R=${2:?root}; REPO=microforge; ARCH=$R/archive; way_back_only=1; }
[ -n "${way_back_only:-}" ] || [ $# -eq 4 ] || { sed -n '2,/^# Stops/p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
[ -n "${way_back_only:-}" ] || { R=$1 MF=$2 W=$3 BR=$4; REPO=microforge; }
H=$(cd "$(dirname "$0")" && pwd)
OLD=$R/repos/$REPO.git ARCH=$R/archive
step=a
trap 'rc=$?; if [ $rc -ne 0 ]; then echo "swap: FAILED in step $step (exit $rc)." >&2; case $step in [abc]) echo "Nothing live was touched: start mf again." >&2;; wb) ;; *) echo "Way back, mf stopped: sh $0 --way-back $R" >&2;; esac; fi' EXIT
die() { echo "swap: $*" >&2; exit 1; }
heartbeat() { python3 -I -c 'import os, sys, time; sys.exit(0 if time.time() - os.path.getmtime(sys.argv[1]) > 60 else 1)' "$R/serve.lock" 2>/dev/null || [ ! -e "$R/serve.lock" ] || die "$R/serve.lock has a fresh heartbeat (under a minute old): mf still holds the root, or stopped just now: wait a minute"; }
# The way back acts only on what is there (mf stopped): the new repo in repos/ goes aside if the old one is in the
# archive; the old one comes back; mf.db comes back only from a COMPLETE copy (renamed into place after a
# compare), which is then used up; the frontier file is emptied. mf.db goes back for ALL repos: use it only
# before mf has run again; after that it also takes back what the other repos did since the swap. Running it twice does nothing more.
way_back() {
  step=wb
  heartbeat   # never under a running mf
  rm -f "$ARCH/mf.db.tmp"
  if [ -d "$ARCH/$REPO-old.git" ]; then
    if [ -e "$OLD" ]; then mv "$OLD" "$ARCH/$REPO-new.git.$(date +%s)"; echo "way back: new repo moved aside in $ARCH"; fi
    chmod -R u+w "$ARCH/$REPO-old.git"; mv "$ARCH/$REPO-old.git" "$OLD"; echo "way back: old repo is back in repos/"
  fi
  if [ -f "$ARCH/mf.db.before-swap" ]; then
    rm -f "$R/mf.db-wal" "$R/mf.db-shm"; mv "$ARCH/mf.db.before-swap" "$R/mf.db"; echo "way back: mf.db is the one before the swap"
  fi
  if [ -e "$R/history/$REPO.frontier" ]; then : > "$R/history/$REPO.frontier"; echo "way back: frontier file emptied"; fi
}
[ -z "${way_back_only:-}" ] || { way_back; echo "way back done: start mf"; exit 0; }
# a. refuse
[ -d "$OLD" ] || die "no $OLD"
[ "$(id -u)" = "$(stat -c %u "$OLD")" ] && [ "$(id -u)" = "$(stat -c %u "$R/mf.db")" ] || die "run this as the owner of $OLD and $R/mf.db (uid $(stat -c %u "$OLD")): sudo -u <owner> sh $0 ..."
heartbeat
# mf is stopped: a mf killed by SIGTERM leaves its mf.db-wal behind (its connections never closed); fold it in, as mf would at its next start
n=$(python3 -I -c 'import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); r = c.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone(); assert r[0] == 0, r; c.close()' "$R/mf.db" 2>&1) || die "mf.db would not checkpoint: $n"
[ ! -s "$R/mf.db-wal" ] || die "$R/mf.db-wal is still not empty after a checkpoint: something holds the db open"
n=$(python3 -I -c 'import sqlite3, sys; print(sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True).execute("SELECT COUNT(*) FROM spawn_boxes WHERE repo = ?", (sys.argv[2],)).fetchone()[0])' "$R/mf.db" "$REPO" 2>&1) || die "spawn_boxes could not be read: $n"
[ "$n" = 0 ] || die "$n job box(es) of $REPO still recorded in mf.db (spawn_boxes): a run is going or was cut off; let it end, or start mf and drain again"
[ ! -e "$ARCH/$REPO-old.git" ] || die "$ARCH/$REPO-old.git exists: a swap was done"
[ ! -e "$W/src.git" ] && [ ! -e "$W/out" ] || die "$W/src.git or $W/out exists from an earlier run: move it aside"
mkdir -p "$W"; grep -v '^#\|^$' "$BR" >"$W/branches.txt" || true
while read -r b; do git --git-dir "$OLD" rev-parse -q --verify "refs/heads/$b" >/dev/null || die "branch $b is not in the repo (edit $BR)"; done <"$W/branches.txt"
OLDMAIN=$(git --git-dir "$OLD" rev-parse refs/heads/main)
# b. a pruned mirror copy: main, tags, __dolt_remote_info__, the listed branches
step=b
git clone -q --mirror --no-local "$OLD" "$W/src.git"
git --git-dir "$W/src.git" for-each-ref --format='%(refname)' | awk -v f="$W/branches.txt" 'BEGIN { while ((getline b < f) > 0) keep["refs/heads/" b] = 1 }
  $0 == "refs/heads/main" || $0 == "refs/heads/__dolt_remote_info__" || /^refs\/tags\// || ($0 in keep) { next } { print "delete " $0 }' \
  | git --git-dir "$W/src.git" update-ref --stdin
# c. rewrite
step=c
python3 -I "$H/rewrite.py" "$W/src.git" "$W/out" >"$W/rewrite.txt" 2>&1 || { tail -5 "$W/rewrite.txt" >&2; die "rewrite.py failed (log $W/rewrite.txt)"; }
tail -2 "$W/rewrite.txt"
[ -s "$W/out/frontier.txt" ] || die "frontier.txt is empty"
NEWMAIN=$(git --git-dir "$W/out/new.git" rev-parse refs/heads/main)
git clone -q --mirror --no-local "$W/out/new.git" "$W/new.git"
git --git-dir "$W/new.git" config --unset-all remote.origin.fetch 2>/dev/null || true; git --git-dir "$W/new.git" remote remove origin 2>/dev/null || true
echo "---- from here the root is changed ----"
# d. the db copy, the archive, the new repo (same owner and mode as the old one)
step=d
mkdir -p "$ARCH"; cp -p "$R/mf.db" "$ARCH/mf.db.tmp"; sync; cmp "$R/mf.db" "$ARCH/mf.db.tmp"; mv "$ARCH/mf.db.tmp" "$ARCH/mf.db.before-swap"
chmod "$(stat -c %a "$OLD")" "$W/new.git"
mv "$OLD" "$ARCH/$REPO-old.git"; chmod -R a-w "$ARCH/$REPO-old.git"
mv "$W/new.git" "$OLD"
# e. the map as a package, the audit line
step=e
P=$R/packages/$REPO/history-map/1; mkdir -p "$P"; cp "$W/out/commit-map.txt" "$W/out/frontier.txt" "$P/"
"$MF" audit history-rewrite --root "$R" --repo-name "$REPO" --old-main "$OLDMAIN" --new-main "$NEWMAIN" --map-package history-map --map-version 1 \
  --map-sha256 "$(sha256sum "$W/out/commit-map.txt" | cut -d' ' -f1)" --archive "archive/$REPO-old.git"
[ "$(git --git-dir "$OLD" show refs/mf/audit:audit.jsonl | wc -l)" -eq 1 ] || die "the new audit log is not one line"
"$MF" audit verify --git-dir "$OLD" >"$W/verify.txt" 2>&1 || { cat "$W/verify.txt" >&2; die "mf audit verify failed"; }
tail -1 "$W/verify.txt"
# f. mf.db: microforge's rows about old commits, in one transaction
step=f
python3 -I - "$R/mf.db" "$REPO" <<'PY'
import sqlite3, sys
db, repo = sys.argv[1:3]
TABLES = """behind_main_seen bisect_retests ci_finished_seen conflict_told github_jobs issue_ci job_failures linger_stretched
main_failure merge_queue merge_ready_seen merger_head passkey_asked queue_failure_seen queue_hold queue_streak remote_jobs
run_causes spawn_boxes spool when_green""".split()
KEYS = ["main-red:", "main-green:", "main-red-run:", "main-told:", "main-followup:", "github-main:"]
c = sqlite3.connect(db, isolation_level=None)
c.execute("BEGIN IMMEDIATE")
have = {r[0] for r in c.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
for t in TABLES:
    if t not in have:
        print(f"  {t}: no such table, skipped"); continue
    n = c.execute(f'DELETE FROM "{t}" WHERE repo = ?', (repo,)).rowcount
    print(f"  {t}: {n} row(s) deleted")
n = c.execute(f"DELETE FROM meta WHERE key IN ({','.join('?' * len(KEYS))})", [k + repo for k in KEYS]).rowcount
print(f"  meta: {n} key(s) deleted")
c.execute("COMMIT"); c.close()
PY
# g. the frontier for the push guard
step=g
mkdir -p "$R/history"; cp "$W/out/frontier.txt" "$R/history/$REPO.frontier"
# h. report
step=h
echo "old main $OLDMAIN -> new main $NEWMAIN; $(du -sh "$OLD" | cut -f1) (old: $(du -sh "$ARCH/$REPO-old.git" | cut -f1))"
echo "carried branches (old -> new):"; awk -v f="$W/branches.txt" 'BEGIN { while ((getline b < f) > 0) keep["refs/heads/" b] = 1 } $1 in keep { print "  " $1 " " substr($2, 1, 12) " -> " substr($4, 1, 12) }' "$W/out/ref-map.txt"
echo "Way back (mf stopped, ONLY before mf is started again: later it also takes back the other repos' rows since): sh $0 --way-back $R"
