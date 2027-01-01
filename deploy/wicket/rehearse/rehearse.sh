#!/bin/sh
# Restore rehearsal (mf-7b2.8): the newest backup in B2, restored into this box's /workspace
# (not a kept volume), then checked. Prints PASS/FAIL per check and exits non-zero on any FAIL.
# Usage: rehearse.sh [--name <backup>] [--key-fingerprint <64 hex>]
# MF_REHEARSE_WORKDIR and MF_REHEARSE_PORT let a test run it outside /workspace and on another port.
set -u
name= fp=
while [ $# -gt 0 ]; do
  case "$1" in
    --name) [ $# -ge 2 ] || { echo "rehearse: --name needs a backup" >&2; exit 2; }; name=$2; shift 2 ;;
    --key-fingerprint) [ $# -ge 2 ] || { echo "rehearse: --key-fingerprint needs 64 hex digits" >&2; exit 2; }; fp=$2; shift 2 ;;
    -h|--help) echo "usage: $0 [--name <backup>] [--key-fingerprint <64 hex>]"; exit 0 ;;
    *) echo "rehearse: unknown argument $1" >&2; exit 2 ;;
  esac
done
W=${MF_REHEARSE_WORKDIR:-/workspace}; port=${MF_REHEARSE_PORT:-18470}
[ -z "$fp" ] || echo "rehearsal key: --key-fingerprint $fp (not the pinned backup key)"
cd "$W"; export TMPDIR="$W/.tmp" HOME="$W/.home"; mkdir -p "$TMPDIR" "$HOME" root/repos
cp b2.toml root/mf.toml
fails=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; fails=$((fails+1)); }
# Logs are optional and are fetched only with --logs; the core backup fetches without them and
# restores fine. The fetch summary names the --logs command that adds them to this directory later.
set -- backup fetch --root root --config b2.toml --into f
[ -z "$name" ] || set -- "$@" --name "$name"
[ -z "$fp" ] || set -- "$@" --key-fingerprint "$fp"
fetch=$(./mf "$@") || { echo "FAIL fetch"; exit 1; }
printf '%s\n' "$fetch"
# Take the tarball path from the first line of what fetch says it fetched ("<path> (<size>
# bytes), ..."); if fetch does not name it clearly, fail rather than guess from file names.
t=$(printf '%s\n' "$fetch" | awk 'NR == 1 { if (!match($0, / \([0-9]+ bytes\)(,| )/)) exit 1; print substr($0, 1, RSTART - 1) }') || { echo "FAIL fetch: its summary did not name the tarball it fetched" >&2; exit 1; }
[ -n "$t" ] || { echo "FAIL fetch: its summary did not name the tarball it fetched" >&2; exit 1; }
case "$t" in
  f/mf-backup-*.tar.*) ;;
  *) echo "FAIL fetch: its summary did not name the tarball it fetched" >&2; exit 1 ;;
esac
[ -f "$t" ] || { echo "FAIL fetch: the tarball it named, $t, is not there" >&2; exit 1; }
# The chain restore.sh applies, oldest first: its count is what the rehearsal restores and reports.
set -- backup chain "$t.manifest" --dir f
[ -z "$fp" ] || set -- "$@" --key-fingerprint "$fp"
layers=$(./mf "$@") || { echo "FAIL chain $t.manifest"; exit 1; }
n=$(printf '%s\n' "$layers" | grep -c . || true)
[ "$n" -gt 0 ] || { echo "FAIL chain $t.manifest: names no layers" >&2; exit 1; }
echo "tarball $(basename "$t") $(wc -c < "$t") bytes; $n layer(s); package files: $(find f/packages -type f | wc -l)"
printf '%s\n' "$layers" | sed 's/^/     layer /'
if [ -n "$fp" ]; then
  MF_BIN="$W/mf" sh restore.sh --key-fingerprint "$fp" "$t" "$W/restored" f/packages || { echo "FAIL restore.sh $t"; exit 1; }
else
  MF_BIN="$W/mf" sh restore.sh "$t" "$W/restored" f/packages || { echo "FAIL restore.sh $t"; exit 1; }
fi
if [ -n "$fp" ]; then
  pass "backup $(basename "$t"): $n layer(s) restored (test key fingerprint $fp, not the pinned backup key)"
else
  pass "backup $(basename "$t"): $n layer(s) restored"
fi
R=$W/restored
mkdir x && ./mf backup unpack "$t" x >/dev/null || { echo "FAIL unpack $t"; exit 1; }
src=$(find x -mindepth 1 -maxdepth 1 -type d -name 'mf-backup-*' -print -quit)
[ -n "$src" ] || { echo "FAIL unpack: $t holds no mf-backup-* directory" >&2; exit 1; }
# A daily layer's *.bundle is an incremental (and unchanged repos may have no bundle): the newest
# layer's repos/<repo>.refs is the exact refs the restore must produce.
repos_checked=0
for rf in "$src"/repos/*.refs; do
  [ -f "$rf" ] || continue
  repos_checked=$((repos_checked+1))
  repo=$(basename "$rf" .refs); g=$R/repos/$repo.git
  LC_ALL=C sort "$rf" > want
  git --git-dir="$g" for-each-ref --format='%(objectname) %(refname)' | LC_ALL=C sort > have
  nrefs=$(wc -l < want)
  if cmp -s want have; then pass "$repo: all $nrefs refs match the newest layer's .refs"; else fail "$repo: refs differ from the newest layer's .refs"; diff want have | head -5; fi
  if git --git-dir="$g" fsck --no-dangling --no-progress >fsck.out 2>&1; then pass "$repo: fsck"; else fail "$repo: fsck"; head -5 fsck.out; fi
  m=$(git --git-dir="$g" rev-parse --verify -q refs/heads/main || echo none); echo "     $repo main $m"
  if ./mf audit verify --git-dir "$g" >audit.out 2>&1; then pass "$repo: audit chain ($(tail -1 audit.out))"; else
    if git --git-dir="$g" rev-parse -q --verify refs/mf/audit >/dev/null; then fail "$repo: audit chain"; tail -3 audit.out; else echo "     $repo: no audit log"; fi
  fi
done
[ "$repos_checked" -gt 0 ] || fail "newest layer: no repos/*.refs to check"
for e in "$src"/repos/*.empty; do [ -f "$e" ] && echo "     $(basename "$e" .empty): empty repo, restored empty"; done
# Archived repositories: both marks, the same, and the refs registered. Each mark the backup holds
# must be back as it was.
./mf repo check-archives --root "$R" >archives 2>archives.err && ok=1 || ok=
while read -r repo owner nrefs; do pass "$repo: archive of $owner, both marks, its $nrefs refs as registered"; done < archives
[ -n "$ok" ] || { fail "archived repositories"; cat archives.err; }
for a in "$src"/repos/*.archived.json; do
  [ -f "$a" ] || continue
  repo=$(basename "$a" .archived.json)
  cmp -s "$a" "$R/repos/$repo.git/mf-archived.json" || fail "$repo: its archive mark is not the newest layer's"
done
if [ -f "$R/audit.jsonl" ]; then
  if ./mf audit verify --file "$R/audit.jsonl" >a.out 2>&1; then pass "token log ($(tail -1 a.out))"; else fail "token log"; tail -3 a.out; fi
fi
nt=$(./mf token list --root "$R" 2>/dev/null | grep -c . || true)
[ "$nt" -gt 0 ] && pass "tokens: mf.db lists $nt line(s)" || fail "tokens: none listed"
np=$(find "$R/packages" -type f | wc -l); nf=$(find f/packages -type f | wc -l)
[ "$np" = "$nf" ] && [ "$np" -gt 0 ] && pass "packages: $np file(s) restored" || fail "packages: $np restored of $nf"
# Serve the restored root and clone each repo over HTTP at main.
mv "$R/mf.toml" "$R/mf.toml.backup"
printf '[serve]\nlisten = "127.0.0.1:%s"\n[ci]\nsandbox = "off"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = "/usr/bin:/bin"\nHOME = "/tmp"\n' "$port" > "$R/mf.toml"
# These tokens are made in the restored copy, so they open nothing on the live forge.
token() { ./mf token add --root "$R" --expires 1h "$@" 2>/dev/null </dev/null | grep -Eo '[A-Za-z0-9_-]{32,}' | head -1; }
tok=$(token --user rehearsal --new-person)
# An archive is read by its owner and the readers in its mark alone: clone it as its owner.
while read -r repo owner _; do
  token --user "${owner#person:}" > "tok-$repo"
  [ -s "tok-$repo" ] || fail "$repo: its owner $owner can't be given a token, so nobody but its readers can read it"
done < archives
./mf serve --root "$R" >serve.log 2>&1 & sp=$!
for i in $(seq 50); do curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
for rf in "$src"/repos/*.refs; do
  [ -f "$rf" ] || continue
  repo=$(basename "$rf" .refs); m=$(git --git-dir="$R/repos/$repo.git" rev-parse --verify -q refs/heads/main) || continue
  t=$tok; [ ! -f "tok-$repo" ] || t=$(cat "tok-$repo")
  if git -c "http.extraHeader=Authorization: Bearer $t" clone -q "http://127.0.0.1:$port/git/$repo.git" "c-$repo" 2>clone.err && [ "$(git -C "c-$repo" rev-parse HEAD)" = "$m" ]; then
    pass "$repo: clones over HTTP at main ${m%"${m#????????????}"}"; else fail "$repo: clone over HTTP"; head -3 clone.err; fi
  [ -f "tok-$repo" ] || continue
  if git -C "c-$repo" -c "http.extraHeader=Authorization: Bearer $t" push -q origin HEAD:refs/heads/rehearsal >push.out 2>&1; then
    fail "$repo: an archive took a push"
  # git shows only the status of a refused push: ask for what it asked, to read the reason.
  elif curl -s -H "Authorization: Bearer $t" "http://127.0.0.1:$port/git/$repo.git/info/refs?service=git-receive-pack" | grep -q 'is an archived repository'; then pass "$repo: refuses its owner's push"
  else fail "$repo: a push failed, but not as one to an archive"; head -3 push.out; fi
done
kill $sp 2>/dev/null || true
wait $sp 2>/dev/null || true
echo "== $fails failure(s)"
exit $fails
