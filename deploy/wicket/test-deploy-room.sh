#!/bin/sh
# Tests deploy.sh's room preflight (mf-wjg): without room for another box beside the running mf it
# leaves that mf serving and doesn't stop or switch anything; with room it checks before stopping,
# then deploys. Fakes git/sg/systemctl/curl; the host's functions are real shell and jq.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
SHA=1111111111111111111111111111111111111111
DIGEST=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi; }

mkdir -p "$T/bin"
cat > "$T/bin/git" <<'GIT'
#!/bin/sh
case "$*" in
  *" ls-remote "*) printf '%s\trefs/heads/main\n' "$SHA"; exit 0 ;;
  *" clone "*)
    # Last argument is the clone directory.
    for a in "$@"; do work=$a; done
    mkdir -p "$work/deploy/wicket/program"
    cp "$REAL/deploy/wicket/mf.yaml" "$work/deploy/wicket/mf.yaml"
    cp "$REAL/deploy/wicket/deploy.sh" "$work/deploy/wicket/deploy.sh"
    printf '#!/bin/sh\necho '\''{"ci":{"status":"pass"}}'\''\n' > "$work/deploy/wicket/program/mf"
    chmod +x "$work/deploy/wicket/program/mf"
    exit 0 ;;
  *" rev-parse HEAD"*) echo "$SHA"; exit 0 ;;
  *" rev-list --first-parent"*) echo "$SHA"; exit 0 ;;
  *" checkout -q --detach "*) exit 0 ;;
  *" merge-base --is-ancestor "*) exit 1 ;;
  *) exit 0 ;;
esac
GIT
cat > "$T/bin/sg" <<'SG'
#!/bin/sh
# sg wicket-operators -c "<command>"; the command is the last argument.
for a in "$@"; do cmd=$a; done
case $cmd in
  *"wicket run --workdir "*)
    room=$(printf '%s\n' "$cmd" | sed -n "s/.*--workdir '\\([^']*\\)'.*/\\1/p")
    cp "$room/check.yaml" "$T/probe.yaml"
    echo probe >> "$T/log"
    case ${ROOM_MODE:-room} in
      ok) exit 0 ;;
      room) echo "not started: no room on this node for the box: memory" >&2; exit 1 ;;
      wait) echo "Error: no available node may take run run_x (4 vCPU, 2048 MiB needed): local (2.0 vCPU, 10110 MiB free), ovh (2.0 vCPU, 8158 MiB free; no label publish (wanted publish=true))" >&2; exit 1 ;;
      bad) echo "wicket run: manifest: unknown field bogus in zone" >&2; exit 1 ;;
      *) exit 2 ;;
    esac ;;
  *build.sh*)
    echo "$DIGEST"; exit 0 ;;
  *"wicket names list --json"*)
    if [ -f "$T/restarted" ]; then
      echo '[{"kind":"public","status":"live","owner":{"zone":"mf","holder":"run_new"}}]'
    else
      echo '[{"kind":"public","status":"live","owner":{"zone":"mf","holder":"run_old"}}]'
    fi
    exit 0 ;;
  *"wicket stop "*) echo "stop $(printf '%s\n' "$cmd" | awk '{print $3}')" >> "$T/log"; exit 0 ;;
  *) echo "unexpected sg command: $cmd" >&2; exit 2 ;;
esac
SG
cat > "$T/bin/systemctl" <<'SYS'
#!/bin/sh
echo "systemctl $*" >> "$T/log"
: > "$T/restarted"
exit 0
SYS
cat > "$T/bin/curl" <<'CURL'
#!/bin/sh
exit 0
CURL
chmod +x "$T/bin/git" "$T/bin/sg" "$T/bin/systemctl" "$T/bin/curl"
export T SHA DIGEST REAL="$repo"

# 1. No room: deploy leaves the running mf alone (no current switch, no stop, no restart).
ROOM_MODE=room MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
  sh "$here/deploy.sh" > "$T/out1" 2>&1
check "no room leaves the old mf running" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0
check "no room says why it deferred" "$(grep -c 'no room on home1 for another 2g box beside mf right now (deferral 1/3' "$T/out1" || true)" 1
[ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] && echo "ok   no room switches nothing" || { echo "FAIL no room switched current/deployed"; fail=1; }
grep -q 'name: mf-deploy-room-check' "$T/probe.yaml" && grep -Eq 'memory: 2g, cpus: [0-9]+' "$T/probe.yaml" && grep -q 'publish: "true"' "$T/probe.yaml" && echo "ok   the probe asks for mf's own size on home1" || { echo "FAIL probe manifest: $(cat "$T/probe.yaml" 2>/dev/null)"; fail=1; }
[ ! -e "$T/share/wicket/deploy-room" ] && echo "ok   the probe directory is removed" || { echo "FAIL probe directory left behind"; fail=1; }

# 1b. Placement's wait for room ran out (wicket's wording since wk-6ynry.18): also no room.
rm -rf "$T/share" "$T/log" "$T/probe.yaml"
ROOM_MODE=wait MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
  sh "$here/deploy.sh" > "$T/out1b" 2>&1 || true
check "placement's no-room wait defers" "$(grep -c 'no room on home1 for another 2g box beside mf right now (deferral 1/3' "$T/out1b" || true)" 1
check "placement's no-room wait leaves the old mf running" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0

# 2. Room: the probe runs before the old run is stopped, then the new build is deployed.
rm -rf "$T/share" "$T/log" "$T/restarted" "$T/probe.yaml"
ROOM_MODE=ok MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
  sh "$here/deploy.sh" > "$T/out2" 2>&1 || { echo "FAIL deploy with room exited $?"; cat "$T/out2"; fail=1; }
probe=$(grep -n '^probe$' "$T/log" | head -1 | cut -d: -f1)
stop=$(grep -n '^stop run_old$' "$T/log" | head -1 | cut -d: -f1)
restart=$(grep -n '^systemctl --user restart mf-wicket$' "$T/log" | head -1 | cut -d: -f1)
[ -n "$probe" ] && [ -n "$stop" ] && [ -n "$restart" ] && [ "$probe" -lt "$stop" ] && [ "$stop" -lt "$restart" ] \
  && echo "ok   room is checked before mf is stopped, then restarted" || { echo "FAIL order: $(cat "$T/log")"; fail=1; }
check "the new commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null)" "$SHA"
check "the new manifest pins the built digest" "$(grep -c "^  digest: $DIGEST$" "$T/share/wicket/$SHA/mf.yaml" || true)" 1

# 3. A non-no-room probe failure fails loudly and still leaves the old mf alone.
rm -rf "$T/share" "$T/log" "$T/restarted" "$T/probe.yaml"
if ROOM_MODE=bad MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
   sh "$here/deploy.sh" > "$T/out3" 2>&1; then
  echo "FAIL a broken probe exited 0"; fail=1
else
  echo "ok   a broken probe exits non-zero"
fi
grep -q 'room check failed (exit 1, not a no-room refusal)' "$T/out3" && echo "ok   a broken probe says so" || { echo "FAIL bad probe output: $(cat "$T/out3")"; fail=1; }
check "a broken probe stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0
[ ! -e "$T/share/wicket/current" ] && echo "ok   a broken probe switches nothing" || { echo "FAIL broken probe switched current"; fail=1; }

# 4. Bounded deferral: three no-room ticks defer, the fourth fails loudly.
rm -rf "$T/share" "$T/log" "$T/restarted" "$T/probe.yaml"
for i in 1 2 3; do
  ROOM_MODE=room MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
    sh "$here/deploy.sh" > "$T/out4.$i" 2>&1 || { echo "FAIL deferral $i exited non-zero"; fail=1; }
done
if ROOM_MODE=room MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH" \
   sh "$here/deploy.sh" > "$T/out4.4" 2>&1; then
  echo "FAIL the fourth no-room deferral exited 0"; fail=1
else
  echo "ok   the fourth no-room deferral exits non-zero"
fi
grep -q 'still no room on home1 for another 2g box beside mf after 3 deferrals' "$T/out4.4" && echo "ok   the bounded deferral says so" || { echo "FAIL bounded deferral output: $(cat "$T/out4.4")"; fail=1; }
check "bounded deferral never stops mf" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0
exit "$fail"
