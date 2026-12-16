#!/bin/sh
# Pin the RustSec advisory database fetched by cargo-deny to the last commit on or before the date
# in advisory-db-date (mf-x9b). A new CI image keeps the same database unless that date is bumped
# in its own commit, so refreshing advisories is a deliberate change each repo can prepare for.
set -eu
root=${1:?usage: pin-advisory-db.sh <advisory-dbs-dir> <date>}
date=${2:?usage: pin-advisory-db.sh <advisory-dbs-dir> <date>}
[ -d "$root" ] || { echo "pin-advisory-db: no advisory databases at $root" >&2; exit 1; }
db=
for d in "$root"/* "$root"/*/*; do
  if [ -e "$d/.git" ]; then db=$d; break; fi
done
[ -n "$db" ] || { echo "pin-advisory-db: cargo deny fetched no advisory database under $root" >&2; exit 1; }
# cargo-deny may fetch a shallow clone: get its history so the date can be resolved.
if [ "$(git -C "$db" rev-parse --is-shallow-repository)" = true ]; then
  git -C "$db" fetch --quiet --unshallow origin \
    || { echo "pin-advisory-db: git fetch --unshallow failed; cannot read the database history for $date" >&2; exit 1; }
fi
rev=$(git -C "$db" rev-list -1 --before="$date 23:59:59 +0000" HEAD)
[ -n "$rev" ] || { echo "pin-advisory-db: no advisory database commit on or before $date" >&2; exit 1; }
git -C "$db" checkout --quiet --detach "$rev"
git -C "$db" clean -q -fdx
# Whatever ref a reader (cargo-deny, rustsec, git) opens, it names the pinned database: move every
# branch, tag and remote-tracking ref to $rev, and drop FETCH_HEAD/ORIG_HEAD's newer commit.
for r in $(git -C "$db" for-each-ref --format='%(refname)'); do
  git -C "$db" update-ref "$r" "$rev"
done
rm -f "$db/.git/FETCH_HEAD" "$db/.git/ORIG_HEAD"
echo "advisory database pinned to $(git -C "$db" log -1 --format='%H %cs' "$rev") (date $date)"
