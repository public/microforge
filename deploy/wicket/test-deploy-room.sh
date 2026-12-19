#!/bin/sh
# Tests deploy.sh's room preflight (mf-wjg, mf-8o9.4): with room it probes before stopping mf and
# deploys without touching CI's drain; with no room it leases CI's drain (--for, renewed before a
# probe), waits for the probe to pass (bounded), then deploys and turns the drain off however it
# ends (success, main moving on, timeout, or a broken probe). A zero poll is rejected. Fakes
# git/sg/systemctl/curl/mf; the host's functions are real shell and jq.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
SHA=1111111111111111111111111111111111111111
DIGEST=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi; }
events() { cat "$T/log" 2>/dev/null || true; }
line() { grep -n "^$1\$" "$T/log" | sed -n "${2:-1}p" | cut -d: -f1; }

mkdir -p "$T/bin"
cat > "$T/bin/git" <<'GIT'
#!/bin/sh
case "$*" in
  *" ls-remote "*)
    n=$(cat "$T/lsremote" 2>/dev/null || echo 0)
    n=$((n + 1))
    printf '%s\n' "$n" > "$T/lsremote"
    if [ "${MAIN_MOVED:-0}" = 1 ] && [ "$n" -ge 3 ]; then
      printf '2222222222222222222222222222222222222222\trefs/heads/main\n'
    else
      printf '%s\trefs/heads/main\n' "$SHA"
    fi
    exit 0 ;;
  *" clone "*)
    # Last argument is the clone directory.
    for a in "$@"; do work=$a; done
    mkdir -p "$work/deploy/wicket/program"
    cp "$REAL/deploy/wicket/mf.yaml" "$work/deploy/wicket/mf.yaml"
    cp "$REAL/deploy/wicket/deploy.sh" "$work/deploy/wicket/deploy.sh"
    cat > "$work/deploy/wicket/program/mf" <<'MF'
#!/bin/sh
case "$*" in
  *" commit "*) printf '{"ci":{"status":"pass"}}\n' ;;
  *"ci drain"*)
    case "$*" in
      *"--off"*) echo "mf ci drain --off" >> "$T/log" ;;
      *"ci drain --for "*)
        if [ "${DRAIN_ON_FAIL:-0}" = 1 ]; then echo "mf: request failed (HTTP 503)" >&2; exit 1; fi
        echo "mf $*" >> "$T/log"
        echo "draining: no new runs start; 1 run(s) still going" ;;
      *) echo "mf: ci drain without --for" >&2; exit 1 ;;
    esac ;;
  *) exit 0 ;;
esac
MF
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
    room=$(printf '%s\n' "$cmd" | sed -n "s/.*--workdir '\([^']*\)'.*/\1/p")
    cp "$room/check.yaml" "$T/probe.yaml"
    echo probe >> "$T/log"
    n=$(cat "$T/probes" 2>/dev/null || echo 0)
    n=$((n + 1))
    printf '%s\n' "$n" > "$T/probes"
    case ${ROOM_MODE:-room} in
      ok) exit 0 ;;
      once) if [ "$n" = 1 ]; then echo "not started: no room on this node for the box: memory" >&2; exit 1; fi; exit 0 ;;
      room) echo "not started: no room on this node for the box: memory" >&2; exit 1 ;;
      wait) echo "Error: no available node may take run run_x (4 vCPU, 2048 MiB needed): local (2.0 vCPU, 10110 MiB free), ovh (2.0 vCPU, 8158 MiB free; no label publish (wanted publish=true))" >&2; exit 1 ;;
      broken-after) if [ "$n" = 1 ]; then echo "not started: no room on this node for the box: memory" >&2; exit 1; else echo "wicket run: manifest: unknown field bogus in zone" >&2; exit 1; fi ;;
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
# CI runs its jobs with MF_JOB (the job id) and MF_SHA set: clear the deploy inputs this test does
# not set itself, so deploy.sh takes its normal path except where a case asks for MF_JOB.
unset MF_JOB MF_SHA MF_BASE MF_REF MF_CA_FILE MF_TOKEN_FILE MF_DEPLOY_PREPARE_ONLY \
  MF_DEPLOY_ROOM_WAIT_S MF_DEPLOY_ROOM_POLL_S MF_DEPLOY_ROOM_DEFER_MAX \
  ROOM_MODE MAIN_MOVED DRAIN_ON_FAIL
export MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH"
reset_t() { rm -rf "$T/share" "$T/log" "$T/probes" "$T/restarted" "$T/probe.yaml" "$T/lsremote"; }
run_deploy() { sh "$here/deploy.sh"; }

# 0. The false timer wording is gone and no deferral counter remains.
if grep -Eq 'timer retries|deferral [0-9]|DEPLOY_ROOM_DEFER' "$here/deploy.sh"; then
  echo "FAIL deploy.sh still claims a retry timer or a deferral counter"; fail=1
else
  echo "ok   no retry-timer or deferral wording in deploy.sh"
fi

# 1. No room: turn CI's drain on, wait for the probe to pass, then deploy and turn the drain off.
reset_t
ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 MF_DEPLOY_ROOM_DRAIN_LEASE_S=42 run_deploy > "$T/out1" 2>&1 || { echo "FAIL no-room-then-room exited $?"; cat "$T/out1"; fail=1; }
grep -q 'no room on home1 for another 2g box beside mf right now; draining: no new runs start' "$T/out1" && echo "ok   no room turns CI's drain on and says so" || { echo "FAIL no-room output: $(cat "$T/out1")"; fail=1; }
grep -q 'waiting up to 5s for room' "$T/out1" && echo "ok   it says how long it will wait" || { echo "FAIL wait bound output: $(cat "$T/out1")"; fail=1; }
grep -q 'room for another 2g box opened after .*s waiting with CI drained; deploying' "$T/out1" && echo "ok   it deploys once room opens" || { echo "FAIL room-open output: $(cat "$T/out1")"; fail=1; }
check "two probes (no room, then room)" "$(grep -c '^probe$' "$T/log" || true)" 2
check "drain lease turned on and renewed" "$(grep -c '^mf ci drain --for 42$' "$T/log" || true)" 2
check "drain turned off once" "$(grep -c '^mf ci drain --off$' "$T/log" || true)" 1
p1=$(line probe 1); on=$(line 'mf ci drain --for 42' 1); renew=$(line 'mf ci drain --for 42' 2); p2=$(line probe 2); stop=$(line 'stop run_old' 1); restart=$(line 'systemctl --user restart mf-wicket' 1); off=$(line 'mf ci drain --off' 1)
[ -n "$p1" ] && [ -n "$on" ] && [ -n "$renew" ] && [ -n "$p2" ] && [ -n "$stop" ] && [ -n "$restart" ] && [ -n "$off" ] \
  && [ "$p1" -lt "$on" ] && [ "$on" -lt "$renew" ] && [ "$renew" -lt "$p2" ] && [ "$p2" -lt "$stop" ] && [ "$stop" -lt "$restart" ] && [ "$restart" -lt "$off" ] \
  && echo "ok   probe, leased drain on, renewal, probe, stop, restart, drain off in order" || { echo "FAIL order: $(events)"; fail=1; }
check "the new commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
check "the new manifest pins the built digest" "$(grep -c "^  digest: $DIGEST$" "$T/share/wicket/$SHA/mf.yaml" || true)" 1
grep -q 'name: mf-deploy-room-check' "$T/probe.yaml" && grep -Eq 'memory: 2g, cpus: [0-9]+' "$T/probe.yaml" && grep -q 'publish: "true"' "$T/probe.yaml" && echo "ok   the probe asks for mf's own size on home1" || { echo "FAIL probe manifest: $(cat "$T/probe.yaml" 2>/dev/null)"; fail=1; }
[ ! -e "$T/share/wicket/deploy-room" ] && [ ! -e "$T/share/wicket/deploy-room-deferred" ] && echo "ok   no probe or deferral state is left" || { echo "FAIL probe/deferral state left behind"; fail=1; }

# 1b. Placement's wait-for-room wording is also a no-room refusal; a zero bound fails loudly, old mf stays.
reset_t
if ROOM_MODE=wait MF_DEPLOY_ROOM_WAIT_S=0 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out1b" 2>&1; then
  echo "FAIL placement's no-room wait with a zero bound exited 0"; fail=1
else
  echo "ok   placement's no-room wait with a zero bound exits non-zero"
fi
grep -q 'no available node may take run' "$T/out1b" && grep -q 'no room on home1 for another 2g box beside mf right now' "$T/out1b" && echo "ok   placement's no-room wording is recognised" || { echo "FAIL placement wording output: $(cat "$T/out1b")"; fail=1; }
grep -q 'still no room on home1 for another 2g box beside mf after 0s waiting with CI drained' "$T/out1b" && echo "ok   it reports the bounded wait giving up" || { echo "FAIL timeout output: $(cat "$T/out1b")"; fail=1; }
check "timed-out wait probed once" "$(grep -c '^probe$' "$T/log" || true)" 1
check "timed-out wait drained once" "$(grep -c '^mf ci drain --for ' "$T/log" || true)" 1
check "timed-out wait turned the drain off" "$(grep -c '^mf ci drain --off$' "$T/log" || true)" 1
check "timed-out wait stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0
[ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] && echo "ok   timed-out wait switches nothing" || { echo "FAIL timed-out wait switched current/deployed"; fail=1; }

# 2. Room at once: the probe runs before mf is stopped, deploys, and never touches CI's drain.
reset_t
ROOM_MODE=ok run_deploy > "$T/out2" 2>&1 || { echo "FAIL deploy with room exited $?"; cat "$T/out2"; fail=1; }
probe=$(line probe 1); stop=$(line 'stop run_old' 1); restart=$(line 'systemctl --user restart mf-wicket' 1)
[ -n "$probe" ] && [ -n "$stop" ] && [ -n "$restart" ] && [ "$probe" -lt "$stop" ] && [ "$stop" -lt "$restart" ] \
  && echo "ok   room is checked before mf is stopped, then restarted" || { echo "FAIL order: $(events)"; fail=1; }
check "with room no drain is touched" "$(grep -c '^mf ci drain' "$T/log" || true)" 0
check "the new commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
check "the new manifest pins the built digest" "$(grep -c "^  digest: $DIGEST$" "$T/share/wicket/$SHA/mf.yaml" || true)" 1

# 3. A non-no-room probe failure fails loudly, touches no drain, and leaves the old mf alone.
reset_t
if ROOM_MODE=bad run_deploy > "$T/out3" 2>&1; then
  echo "FAIL a broken probe exited 0"; fail=1
else
  echo "ok   a broken probe exits non-zero"
fi
grep -q 'room check failed (exit 1, not a no-room refusal)' "$T/out3" && echo "ok   a broken probe says so" || { echo "FAIL bad probe output: $(cat "$T/out3")"; fail=1; }
check "a broken probe stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0
check "a broken probe touches no drain" "$(grep -c '^mf ci drain' "$T/log" || true)" 0
[ ! -e "$T/share/wicket/current" ] && echo "ok   a broken probe switches nothing" || { echo "FAIL broken probe switched current"; fail=1; }

# 4. A probe that breaks while waiting (after draining turned on) exits 1 and turns the drain off.
reset_t
if ROOM_MODE=broken-after MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out4" 2>&1; then
  echo "FAIL a probe breaking after no room exited 0"; fail=1
else
  echo "ok   a probe breaking after no room exits non-zero"
fi
grep -q 'room check failed (exit 1, not a no-room refusal) while waiting for room after draining CI' "$T/out4" && echo "ok   it says the wait probe broke" || { echo "FAIL broken-after output: $(cat "$T/out4")"; fail=1; }
check "broken-after probed twice" "$(grep -c '^probe$' "$T/log" || true)" 2
check "broken-after leased drain on and renewed once" "$(grep -c '^mf ci drain --for ' "$T/log" || true)" 2
check "broken-after turned the drain off" "$(grep -c '^mf ci drain --off$' "$T/log" || true)" 1
check "broken-after stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0

# 5. A deploy job whose main moves on while waiting for room does not restart, and turns the drain off.
reset_t
MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out5" 2>&1 || { echo "FAIL moved-main wait exited $?"; cat "$T/out5"; fail=1; }
grep -q 'main or the deployed commit moved past .* while waiting for room; not restarting' "$T/out5" && echo "ok   a moved main leaves the restart to the newer deploy" || { echo "FAIL moved-main output: $(cat "$T/out5")"; fail=1; }
check "moved-main enabled/renewed then disabled drain" "$(grep -c '^mf ci drain --for ' "$T/log" || true)/$(grep -c '^mf ci drain --off$' "$T/log" || true)" "2/1"
check "moved-main stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0

# 6. Failing to turn the drain on fails loudly and leaves the old mf serving.
reset_t
if DRAIN_ON_FAIL=1 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out6" 2>&1; then
  echo "FAIL failed drain-on exited 0"; fail=1
else
  echo "ok   failed drain-on exits non-zero"
fi
grep -q "turning CI's drain on failed" "$T/out6" && echo "ok   failed drain-on says so" || { echo "FAIL drain-on output: $(cat "$T/out6")"; fail=1; }
check "failed drain-on probes once and stops nothing" "$(grep -c '^probe$' "$T/log" || true)/$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" "1/0"
[ ! -e "$T/share/wicket/current" ] && echo "ok   failed drain-on switches nothing" || { echo "FAIL failed drain-on switched current"; fail=1; }

# 7. A zero poll would spin: reject it before draining.
reset_t
if ROOM_MODE=room MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=0 run_deploy > "$T/out7" 2>&1; then
  echo "FAIL zero poll exited 0"; fail=1
else
  echo "ok   zero poll exits non-zero"
fi
grep -q 'MF_DEPLOY_ROOM_POLL_S must be seconds (1 or more)' "$T/out7" && echo "ok   zero poll is rejected" || { echo "FAIL zero poll output: $(cat "$T/out7")"; fail=1; }
check "zero poll probes once and never drains" "$(grep -c '^probe$' "$T/log" || true)/$(grep -c '^mf ci drain' "$T/log" || true)" "1/0"
check "zero poll stops nothing" "$(grep -c 'stop run_old\|systemctl ' "$T/log" || true)" 0

exit "$fail"
