#!/bin/sh
# Restore rehearsal (mf-7b2.8): the newest backup in B2, restored into this box's /workspace
# (not a kept volume), then checked. Prints PASS/FAIL per check and exits non-zero on any FAIL.
set -u
W=/workspace; cd "$W"; export TMPDIR=$W/.tmp HOME=$W/.home; mkdir -p "$TMPDIR" "$HOME" root/repos
cp b2.toml root/mf.toml
fails=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; fails=$((fails+1)); }
# Logs are optional and are fetched only with --logs; the core backup fetches without them and
# restores fine. The fetch summary names the --logs command that adds them to this directory later.
./mf backup fetch --root root --config b2.toml --into f || { echo "FAIL fetch"; exit 1; }
t=$(ls f/mf-backup-*.tar.* | head -1); echo "tarball $(basename "$t") $(wc -c < "$t") bytes; package files: $(find f/packages -type f | wc -l)"
MF_BIN=$W/mf sh restore.sh "$t" "$W/restored" f/packages || { echo "FAIL restore.sh"; exit 1; }
R=$W/restored
mkdir x && tar -xf "$t" -C x && src=$(echo x/mf-backup-*)
for b in "$src"/repos/*.bundle; do
  repo=$(basename "$b" .bundle); g=$R/repos/$repo.git
  git bundle list-heads "$b" | grep ' refs/' | sort > want
  git --git-dir="$g" for-each-ref --format='%(objectname) %(refname)' | sort > have
  n=$(wc -l < want)
  if cmp -s want have; then pass "$repo: all $n refs match the bundle"; else fail "$repo: refs differ from the bundle"; diff want have | head -5; fi
  if git --git-dir="$g" fsck --no-dangling --no-progress >fsck.out 2>&1; then pass "$repo: fsck"; else fail "$repo: fsck"; head -5 fsck.out; fi
  m=$(git --git-dir="$g" rev-parse --verify -q refs/heads/main || echo none); echo "     $repo main $m"
  if ./mf audit verify --git-dir "$g" >audit.out 2>&1; then pass "$repo: audit chain ($(tail -1 audit.out))"; else
    if git --git-dir="$g" rev-parse -q --verify refs/mf/audit >/dev/null; then fail "$repo: audit chain"; tail -3 audit.out; else echo "     $repo: no audit log"; fi
  fi
done
for e in "$src"/repos/*.empty; do [ -e "$e" ] && echo "     $(basename "$e" .empty): empty repo, restored empty"; done
if [ -f "$R/audit.jsonl" ]; then
  if ./mf audit verify --file "$R/audit.jsonl" >a.out 2>&1; then pass "token log ($(tail -1 a.out))"; else fail "token log"; tail -3 a.out; fi
fi
nt=$(./mf token list --root "$R" 2>/dev/null | grep -c . || true)
[ "$nt" -gt 0 ] && pass "tokens: mf.db lists $nt line(s)" || fail "tokens: none listed"
np=$(find "$R/packages" -type f | wc -l); nf=$(find f/packages -type f | wc -l)
[ "$np" = "$nf" ] && [ "$np" -gt 0 ] && pass "packages: $np file(s) restored" || fail "packages: $np restored of $nf"
# Serve the restored root and clone each repo over HTTP at main.
mv "$R/mf.toml" "$R/mf.toml.backup"
printf '[serve]\nlisten = "127.0.0.1:18470"\n[ci]\nsandbox = "off"\njobs = 1\ntimeout_s = 60\n[ci.env]\nPATH = "/usr/bin:/bin"\nHOME = "/tmp"\n' > "$R/mf.toml"
tok=$(./mf token add --root "$R" --user rehearsal --new-person --expires 1h 2>/dev/null | grep -Eo '[A-Za-z0-9_-]{32,}' | head -1)
./mf serve --root "$R" >serve.log 2>&1 & sp=$!
for i in $(seq 50); do curl -fsS http://127.0.0.1:18470/healthz >/dev/null 2>&1 && break; sleep 0.2; done
for b in "$src"/repos/*.bundle; do
  repo=$(basename "$b" .bundle); m=$(git --git-dir="$R/repos/$repo.git" rev-parse --verify -q refs/heads/main) || continue
  if git -c "http.extraHeader=Authorization: Bearer $tok" clone -q "http://127.0.0.1:18470/git/$repo.git" "c-$repo" 2>clone.err && [ "$(git -C "c-$repo" rev-parse HEAD)" = "$m" ]; then
    pass "$repo: clones over HTTP at main ${m%"${m#????????????}"}"; else fail "$repo: clone over HTTP"; head -3 clone.err; fi
done
kill $sp 2>/dev/null
echo "== $fails failure(s)"
exit $fails
