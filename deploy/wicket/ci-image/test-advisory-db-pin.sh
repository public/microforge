#!/bin/sh
# Tests the CI image's advisory database date pin (mf-x9b): pin-advisory-db.sh checks out the
# database commit for the date and points every ref at it, and build.sh stages the date and script
# for the Dockerfile. Wired into CI by tests/deploy_scripts.rs.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi; }

date=$(cat "$here/advisory-db-date")
case $date in
  [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]) ;;
  *) echo "FAIL advisory-db-date is not YYYY-MM-DD: $date"; exit 1 ;;
esac

# Build an advisory-db origin with three dated commits, and a shallow clone like cargo-deny's.
git init -q --bare "$T/origin.git"
git init -q "$T/work"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
commit() { echo "$2" > "$T/work/f"; git -C "$T/work" add f; GIT_AUTHOR_DATE="$1 12:00:00 +0000" GIT_COMMITTER_DATE="$1 12:00:00 +0000" git -C "$T/work" commit -q -m "$2"; git -C "$T/work" rev-parse HEAD; }
first=$(commit 2026-12-08 old)
pinned=$(commit 2026-12-10 pin)
latest=$(commit 2026-12-12 new)
git -C "$T/work" push -q "$T/origin.git" HEAD:refs/heads/main
mkdir -p "$T/dbs"
git clone -q --depth 1 --branch main "file://$T/origin.git" "$T/dbs/advisory-db"
# The kinds of newer pointers cargo-deny's clone can leave around.
git -C "$T/dbs/advisory-db" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
printf '%s\t\tbranch main\n' "$latest" > "$T/dbs/advisory-db/.git/FETCH_HEAD"
printf '%s\n' "$latest" > "$T/dbs/advisory-db/.git/ORIG_HEAD"
check "the shallow clone starts at the newest database" "$(git -C "$T/dbs/advisory-db" rev-parse HEAD)" "$latest"
out=$(sh "$here/pin-advisory-db.sh" "$T/dbs" "$date")
check "the database is checked out at the commit for the pinned date" "$(git -C "$T/dbs/advisory-db" rev-parse HEAD)" "$pinned"
check "and its tree is that commit's" "$(cat "$T/dbs/advisory-db/f")" pin
printf '%s\n' "$out" | grep -q "$pinned" && printf '%s\n' "$out" | grep -q "date $date" && echo "ok   the pin reports the commit and date" || { echo "FAIL pin output: $out"; fail=1; }
bad=0
n=0
for r in $(git -C "$T/dbs/advisory-db" for-each-ref --format='%(refname)'); do
  n=$((n + 1))
  got=$(git -C "$T/dbs/advisory-db" rev-parse "$r^{commit}")
  [ "$got" = "$pinned" ] || { echo "FAIL ref $r still resolves to $got"; bad=1; }
done
[ "$n" -gt 0 ] && [ "$bad" = 0 ] && echo "ok   all $n refs resolve to the pinned commit" || fail=1
for r in refs/remotes/origin/HEAD refs/remotes/origin/main FETCH_HEAD ORIG_HEAD; do
  if got=$(git -C "$T/dbs/advisory-db" rev-parse --verify -q "$r^{commit}"); then
    [ "$got" = "$pinned" ] || { echo "FAIL $r resolves to $got"; fail=1; }
  fi
done
[ ! -e "$T/dbs/advisory-db/.git/FETCH_HEAD" ] && [ ! -e "$T/dbs/advisory-db/.git/ORIG_HEAD" ] && echo "ok   FETCH_HEAD and ORIG_HEAD are gone" || { echo "FAIL newer pointer files left"; fail=1; }

# A date before the database's first commit fails rather than leaving HEAD unpinned.
if sh "$here/pin-advisory-db.sh" "$T/dbs" 2000-01-01 >/dev/null 2>&1; then
  echo "FAIL a date with no commit fails"; fail=1
else
  check "a date with no commit fails" "$([ "$(git -C "$T/dbs/advisory-db" rev-parse HEAD)" = "$pinned" ] && echo unchanged || echo moved)" unchanged
fi

# A failed unshallow says so, not just "no commit on or before".
mkdir -p "$T/bad"
git clone -q --depth 1 --branch main "file://$T/origin.git" "$T/bad/advisory-db"
git -C "$T/bad/advisory-db" remote set-url origin "file://$T/no-such-origin"
if out=$(sh "$here/pin-advisory-db.sh" "$T/bad" "$date" 2>&1); then
  echo "FAIL a failed unshallow succeeds"; fail=1
else
  printf '%s\n' "$out" | grep -q "unshallow failed" && echo "ok   a failed unshallow is named" || { echo "FAIL unshallow error: $out"; fail=1; }
fi

# build.sh puts the Dockerfile, date and pin script in wicket's build context. Its own repo is a
# throwaway clone with main, so this doesn't depend on the checkout running the test having main.
mkdir -p "$T/mf/deploy/wicket/ci-image" "$T/bin" "$T/cap" "$T/wicket"
cp "$here/Dockerfile" "$here/build.sh" "$here/advisory-db-date" "$here/pin-advisory-db.sh" "$T/mf/deploy/wicket/ci-image/"
echo m > "$T/mf/m"; git -C "$T/mf" init -q; git -C "$T/mf" add .; git -C "$T/mf" commit -q -m m; git -C "$T/mf" branch -M main
printf '#!/bin/sh\ncase "$1 $2" in\n  "image --dir") cp -a "$3"/. "$CAPTURE"/; echo built ;;\n  "image digest") echo sha256:fake ;;\n  *) exit 2 ;;\nesac\n' > "$T/bin/wicket"
chmod +x "$T/bin/wicket"
git init -q "$T/wicket"
echo w > "$T/wicket/w"; git -C "$T/wicket" add w; git -C "$T/wicket" commit -q -m w
git -C "$T/wicket" branch -M main
CAPTURE=$T/cap PATH=$T/bin:$PATH sh "$T/mf/deploy/wicket/ci-image/build.sh" "$T/wicket" test-tag >/dev/null
[ -f "$T/cap/Dockerfile" ] && [ -f "$T/cap/advisory-db-date" ] && [ -f "$T/cap/pin-advisory-db.sh" ] && echo "ok   build.sh stages the date and pin script" || { echo "FAIL build.sh context lacks the pinned database files"; fail=1; }
grep -q 'pin-advisory-db.sh /usr/local/cargo/advisory-dbs' "$T/cap/Dockerfile" && grep -q 'advisory-db-date' "$T/cap/Dockerfile" && echo "ok   the Dockerfile pins the fetched database" || { echo "FAIL Dockerfile doesn't pin the advisory database"; fail=1; }
grep -q 'cargo deny check advisories --disable-fetch' "$T/cap/Dockerfile" && echo "ok   the Dockerfile checks deny against the pinned database before a digest is printed" || { echo "FAIL Dockerfile doesn't check deny"; fail=1; }

exit "$fail"
