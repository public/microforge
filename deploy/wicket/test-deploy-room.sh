#!/bin/sh
# Tests deploy.sh's room preflight (mf-wjg, mf-8o9.4): with room it probes before stopping mf and
# deploys without touching CI's drain; with no room it leases CI's drain (--for, renewed before a
# probe), waits for the probe to pass (bounded), then deploys and turns the drain off however it
# ends (success, main moving on, timeout, or a broken probe). A zero poll is rejected. mf is a wicket
# standing program (mf-mcc): it deploys with `wicket program deploy mf`, installs the first time,
# and a deploy whose mf never comes back deploys the previous manifest again (rollback, case 8). Fakes
# git/sg/curl/mf; the host's functions are real shell and jq.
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
    # LSREMOTE_FAIL=n: the first n reads fail, as mf dropping connections after a restart (mf-g9fu).
    # LSREMOTE_FAIL_FROM=n: read n and every one after fail, as mf gone after the first reads.
    if [ "$n" -le "${LSREMOTE_FAIL:-0}" ] || [ "$n" -ge "${LSREMOTE_FAIL_FROM:-999999}" ]; then echo "fatal: unable to access '$MF_URL/git/microforge.git/': Recv failure: Connection reset by peer" >&2; exit 128; fi
    [ ! -f "$MF_SHARE/wicket/next-deploy" ] || cp "$MF_SHARE/wicket/next-deploy" "$T/seen-next-deploy"
    if [ "${MAIN_MOVED:-0}" = 1 ] && [ "$n" -ge "${MOVE_AT:-3}" ]; then
      printf '2222222222222222222222222222222222222222\trefs/heads/main\n'
    else
      printf '%s\trefs/heads/main\n' "$SHA"
    fi
    exit 0 ;;
  *" clone "*)
    # Last argument is the clone directory.
    for a in "$@"; do work=$a; done
    # CLONE_FAIL=n: the first n clones fail part way, leaving a directory (mf-g9fu).
    c=$(cat "$T/clones" 2>/dev/null || echo 0); c=$((c + 1)); printf '%s\n' "$c" > "$T/clones"
    if [ "$c" -le "${CLONE_FAIL:-0}" ]; then mkdir -p "$work"; echo "error: RPC failed; HTTP 502" >&2; exit 128; fi
    [ ! -e "$work" ] || { echo "fatal: destination path '$work' already exists" >&2; exit 128; }
    mkdir -p "$work/deploy/wicket/program"
    cp "$REAL/deploy/wicket/mf.yaml" "$work/deploy/wicket/mf.yaml"
    # RESERVE=n: mf's own box reserves n vCPUs (mf-8wem); the shipped mf.yaml may not say yet.
    if [ -n "${RESERVE:-}" ]; then
      # RESERVE=none: no cpus_reserve at all.
      if [ "$RESERVE" = none ]; then lim='limits: { memory: 2g, cpus: 4 }'; else lim="limits: { memory: 2g, cpus: 4, cpus_reserve: $RESERVE }"; fi
      sed -i "s|^    limits: { memory: 2g, cpus: 4[^}]*}|    $lim|" "$work/deploy/wicket/mf.yaml"
      grep -q "$lim" "$work/deploy/wicket/mf.yaml" || { echo "test: RESERVE not applied" >&2; exit 1; }
    fi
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
  *" log "*) printf '%s\n' "${LOG_MSG:-}"; exit 0 ;;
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
    cat "$T/clock" > "$T/probe-at"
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
    if [ -n "${NOHOLDER:-}" ] && [ ! -f "$T/holder" ]; then echo '[]'; exit 0; fi
    printf '[{"kind":"public","status":"live","owner":{"zone":"mf","holder":"%s"}}]\n' "$(cat "$T/holder" 2>/dev/null || echo run_old)"
    exit 0 ;;
  *) echo "unexpected sg command: $cmd" >&2; exit 2 ;;
esac
SG
cat > "$T/bin/sudo" <<'SUDO'
#!/bin/sh
# deploy.sh's only sudo uses (mf-t9mo): `sudo -n wicket program list|install|deploy`. The manifest
# path must arrive as one argument. SUDO_REFUSE=1: sudo wants a password (-n fails), nothing runs.
[ "$1" = -n ] || { echo "sudo without -n" >&2; exit 2; }
shift
if [ "${SUDO_REFUSE:-0}" = 1 ]; then echo "sudo: a password is required" >&2; echo "sudo refused" >> "$T/log"; exit 1; fi
[ "$1" = wicket ] && [ "$2" = program ] || { echo "unexpected sudo command: $*" >&2; exit 2; }
case "$3" in
  list)
    [ "${PROG:-installed}" != fail ] || { echo "wicket: daemon unreachable" >&2; exit 1; }
    if [ "${PROG:-installed}" = none ]; then echo '[]'; else echo '[{"name":"mf","digest":"sha256:x"}]'; fi
    exit 0 ;;
  install) case "$4" in --node=?*) ;; *) echo "bad install argv: $*" >&2; exit 2 ;; esac; [ "$#" = 5 ] || { echo "bad install argv: $*" >&2; exit 2; }; kind=install; man=$5 ;;
  deploy) [ "$4" = mf ] && [ "$#" = 5 ] || { echo "bad deploy argv: $*" >&2; exit 2; }; kind=deploy; man=$5 ;;
  *) echo "unexpected sudo wicket program $3" >&2; exit 2 ;;
esac
# The manifest's directory is the commit's: log which, and move the name to a new run unless
# that commit is the BAD one (its mf never comes back).
case "$man" in */mf.yaml) ;; *) echo "manifest argument is $man" >&2; exit 2 ;; esac
c=$(basename "$(dirname "$man")")
if [ "$kind" = deploy ] && [ -n "${REFUSE:-}" ]; then echo "wicket: manifest refused" >&2; exit 1; fi
echo "program $kind mf $c" >> "$T/log"
cat "$T/clock" > "$T/deploy-at"
[ -e "$T/restarted" ] || : > "$T/restarted"
if [ "$c" != "${BAD_SHA:-none}" ]; then
  n=$(cat "$T/runs" 2>/dev/null || echo 0); n=$((n + 1)); printf '%s\n' "$n" > "$T/runs"
  echo "run_$n" > "$T/holder"
fi
exit 0
SUDO
cat > "$T/bin/systemctl" <<'SYS'
#!/bin/sh
# Only `--user is-active --quiet mf-wicket` is ever asked: the old unit, active when UNIT_ACTIVE=1.
[ "${UNIT_ACTIVE:-0}" = 1 ]
SYS
cat > "$T/bin/curl" <<'CURL'
#!/bin/sh
# A build is published unless UNBUILT names its commit (mf-pvjf).
case "$*" in *"packages/mf-main/${UNBUILT:-none-}"*) exit 22 ;; esac
exit 0
CURL
# A clock of the test's own (mf-qgrj): `date +%s` reads $T/clock and `sleep N` adds N to it without
# waiting, so how long a loaded box takes to start deploy.sh cannot change what a case sees (a 3 s
# window left was gone before deploy.sh ran, CI 9331 and 9347), and the waits take no time. Any
# other date use (formatting a time) is the real one.
/bin/date +%s > "$T/clock"
cat > "$T/bin/date" <<'DATE'
#!/bin/sh
case "$*" in
  +%s) cat "$T/clock" ;;
  *) exec /bin/date "$@" ;;
esac
DATE
cat > "$T/bin/sleep" <<'SLEEP'
#!/bin/sh
echo $(( $(cat "$T/clock") + ${1%%.*} )) > "$T/clock"
SLEEP
chmod +x "$T/bin/date" "$T/bin/sleep"
chmod +x "$T/bin/git" "$T/bin/sg" "$T/bin/curl" "$T/bin/systemctl" "$T/bin/sudo"
export T SHA DIGEST REAL="$repo"
# CI runs its jobs with MF_JOB (the job id) and MF_SHA set: clear the deploy inputs this test does
# not set itself, so deploy.sh takes its normal path except where a case asks for MF_JOB.
unset MF_JOB MF_SHA MF_BASE MF_REF MF_CA_FILE MF_TOKEN_FILE MF_DEPLOY_PREPARE_ONLY \
  MF_DEPLOY_ROOM_WAIT_S MF_DEPLOY_ROOM_POLL_S MF_DEPLOY_ROOM_DEFER_MAX \
  RESERVE MF_DEPLOY_WINDOW_S MF_DEPLOY_WAIT_POLL_S MF_DEPLOY_NOW LOG_MSG MOVE_AT UNBUILT \
  ROOM_MODE MAIN_MOVED DRAIN_ON_FAIL PROG BAD_SHA REFUSE SUDO_REFUSE MF_NODE NOHOLDER UNIT_ACTIVE MF_DEPLOY_INSTALL
export MF_DEPLOY_WINDOW_S=0   # no grouping unless a case asks (14)
# No wait for wicket's store collection unless a case asks (15): the real clock's minute must not
# change what the other cases see.
export MF_DEPLOY_STORE_FROM=0 MF_DEPLOY_STORE_TO=0
export MF_DEPLOY_HEALTH_TRIES=3 MF_DEPLOY_HEALTH_POLL_S=1
export MF_URL=https://mf.test MF_TOKEN=x MF_SHARE="$T/share" PATH="$T/bin:$PATH"
reset_t() { rm -rf "$T/probe-at" "$T/deploy-at" "$T/share" "$T/log" "$T/probes" "$T/restarted" "$T/holder" "$T/runs" "$T/probe.yaml" "$T/lsremote" "$T/clones" "$T/seen-next-deploy"; }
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
check "drain lease turned on and renewed" "$(grep -c "^mf ci drain --for 42 --except microforge@$SHA\$" "$T/log" || true)" 2
check "drain turned off once" "$(grep -c '^mf ci drain --off$' "$T/log" || true)" 1
p1=$(line probe 1); on=$(line "mf ci drain --for 42 --except microforge@$SHA" 1); renew=$(line "mf ci drain --for 42 --except microforge@$SHA" 2); p2=$(line probe 2); stop=$(line "program deploy mf $SHA" 1); restart=$stop; off=$(line 'mf ci drain --off' 1)
[ -n "$p1" ] && [ -n "$on" ] && [ -n "$renew" ] && [ -n "$p2" ] && [ -n "$stop" ] && [ -n "$restart" ] && [ -n "$off" ] \
  && [ "$p1" -lt "$on" ] && [ "$on" -lt "$renew" ] && [ "$renew" -lt "$p2" ] && [ "$p2" -lt "$stop" ] && [ "$stop" -le "$restart" ] && [ "$restart" -lt "$off" ] \
  && echo "ok   probe, leased drain on, renewal, probe, program deploy, drain off in order" || { echo "FAIL order: $(events)"; fail=1; }
check "the new commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
check "the new manifest pins the built digest" "$(grep -c "^  digest: $DIGEST$" "$T/share/wicket/$SHA/mf.yaml" || true)" 1
grep -q 'name: mf-deploy-room-check' "$T/probe.yaml" && grep -Eq 'memory: 2g, cpus: [0-9]+' "$T/probe.yaml" && grep -q 'publish: "true"' "$T/probe.yaml" && echo "ok   the probe asks for mf's own size on home1" || { echo "FAIL probe manifest: $(cat "$T/probe.yaml" 2>/dev/null)"; fail=1; }
[ ! -e "$T/share/wicket/deploy-room" ] && [ ! -e "$T/share/wicket/deploy-room-deferred" ] && echo "ok   no probe or deferral state is left" || { echo "FAIL probe/deferral state left behind"; fail=1; }

# 1a. The probe reserves what mf's own box reserves (mf-8wem): zone.own.limits cpus_reserve, else its cpus.
reset_t
RESERVE=1 ROOM_MODE=ok run_deploy > "$T/out1a" 2>&1 || { echo "FAIL a deploy with a reserve exited $?"; cat "$T/out1a"; fail=1; }
unset RESERVE   # dash keeps a variable set before a function call
grep -q 'limits: { memory: 2g, cpus: 4, cpus_reserve: 1, timeout: 2m }' "$T/probe.yaml" && echo "ok   the probe reserves mf's own cpus_reserve (1), not its 4 cpus" || { echo "FAIL probe with reserve: $(cat "$T/probe.yaml" 2>/dev/null)"; fail=1; }
reset_t
RESERVE=none ROOM_MODE=ok run_deploy > "$T/out1c" 2>&1 || { echo "FAIL a deploy without a reserve exited $?"; fail=1; }
unset RESERVE
grep -q 'cpus: 4, cpus_reserve: 4, timeout: 2m' "$T/probe.yaml" && echo "ok   with no cpus_reserve the probe reserves mf's cpus" || { echo "FAIL probe without reserve: $(cat "$T/probe.yaml" 2>/dev/null)"; fail=1; }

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
check "timed-out wait stops nothing" "$(grep -c 'program deploy\|program install' "$T/log" || true)" 0
[ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] && echo "ok   timed-out wait switches nothing" || { echo "FAIL timed-out wait switched current/deployed"; fail=1; }

# 2. Room at once: the probe runs before mf is stopped, deploys, and never touches CI's drain.
reset_t
ROOM_MODE=ok run_deploy > "$T/out2" 2>&1 || { echo "FAIL deploy with room exited $?"; cat "$T/out2"; fail=1; }
probe=$(line probe 1); stop=$(line "program deploy mf $SHA" 1); restart=$stop
[ -n "$probe" ] && [ -n "$stop" ] && [ -n "$restart" ] && [ "$probe" -lt "$stop" ] \
  && echo "ok   room is checked before mf is deployed" || { echo "FAIL order: $(events)"; fail=1; }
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
check "a broken probe stops nothing" "$(grep -c 'program deploy\|program install' "$T/log" || true)" 0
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
check "broken-after stops nothing" "$(grep -c 'program deploy\|program install' "$T/log" || true)" 0

# 5. A deploy job whose main moves on while waiting for room does not restart, and turns the drain off.
reset_t
MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out5" 2>&1 || { echo "FAIL moved-main wait exited $?"; cat "$T/out5"; fail=1; }
grep -q 'main or the deployed commit moved past .* while waiting for room; not restarting' "$T/out5" && echo "ok   a moved main leaves the restart to the newer deploy" || { echo "FAIL moved-main output: $(cat "$T/out5")"; fail=1; }
check "moved-main enabled/renewed then disabled drain" "$(grep -c '^mf ci drain --for ' "$T/log" || true)/$(grep -c '^mf ci drain --off$' "$T/log" || true)" "2/1"
check "moved-main stops nothing" "$(grep -c 'program deploy\|program install' "$T/log" || true)" 0

# 6. Failing to turn the drain on fails loudly and leaves the old mf serving.
reset_t
if DRAIN_ON_FAIL=1 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out6" 2>&1; then
  echo "FAIL failed drain-on exited 0"; fail=1
else
  echo "ok   failed drain-on exits non-zero"
fi
grep -q "turning CI's drain on failed" "$T/out6" && echo "ok   failed drain-on says so" || { echo "FAIL drain-on output: $(cat "$T/out6")"; fail=1; }
check "failed drain-on probes once and stops nothing" "$(grep -c '^probe$' "$T/log" || true)/$(grep -c 'program deploy\|program install' "$T/log" || true)" "1/0"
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
check "zero poll stops nothing" "$(grep -c 'program deploy\|program install' "$T/log" || true)" 0

# 8. Rollback (mf-mcc): a deploy whose mf never holds the name again deploys the PREVIOUS commit's
# manifest, waits for it to hold the name, exits 1, and leaves `deployed` and `current` on the
# previous commit. A first deploy goes through, then the second one is the bad build.
SHA2=3333333333333333333333333333333333333333
reset_t
ROOM_MODE=ok run_deploy > "$T/out8a" 2>&1 || { echo "FAIL rollback case: the first deploy exited $?"; cat "$T/out8a"; fail=1; }
check "rollback case: the first commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
if SHA=$SHA2 BAD_SHA=$SHA2 ROOM_MODE=ok run_deploy > "$T/out8" 2>&1; then
  echo "FAIL a deploy whose mf never came back exited 0"; fail=1
else
  echo "ok   a deploy whose mf never came back exits non-zero"
fi
grep -q "mf did not come back on $SHA2; deploying .*$SHA's manifest again" "$T/out8" && grep -q "rolled back to .*$SHA; $SHA2 is not deployed" "$T/out8" \
  && echo "ok   it says it rolled back" || { echo "FAIL rollback output: $(cat "$T/out8")"; fail=1; }
check "rollback deploys the bad commit, then the previous one" "$(grep '^program deploy mf' "$T/log" | tail -2 | tr '\n' ' ')" "program deploy mf $SHA2 program deploy mf $SHA "
check "the previous commit stays deployed" "$(cat "$T/share/wicket/deployed")" "$SHA"
check "current points at the previous commit" "$(basename "$(readlink "$T/share/wicket/current")")" "$SHA"
check "the rollback brought a new run up" "$(cat "$T/holder")" "run_2"

# 8b. With nothing to roll back to, a build that never comes back is said so and exits 1.
reset_t
if SHA=$SHA2 BAD_SHA=$SHA2 ROOM_MODE=ok run_deploy > "$T/out8b" 2>&1; then
  echo "FAIL a first deploy that never came back exited 0"; fail=1
else
  echo "ok   a first deploy that never came back exits non-zero"
fi
grep -q 'nothing to deploy back to' "$T/out8b" && echo "ok   it says there is nothing to roll back to" || { echo "FAIL no-prev output: $(cat "$T/out8b")"; fail=1; }
check "no rollback deploy without a previous commit" "$(grep -c '^program deploy mf' "$T/log" || true)" 1

# 9. mf not yet a standing program and nothing serves it: the first deploy installs it on home1.
reset_t
NOHOLDER=1 PROG=none ROOM_MODE=ok run_deploy > "$T/out9" 2>&1 || { echo "FAIL install case exited $?"; cat "$T/out9"; fail=1; }
check "the first deploy installs mf" "$(grep -c "^program install mf $SHA\$" "$T/log" || true)/$(grep -c '^program deploy' "$T/log" || true)" "1/0"
check "the installed commit is recorded" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"

# 9b. Not installed but a run holds mf's name (the old unit's): never install beside it, switch nothing.
reset_t
if PROG=none ROOM_MODE=ok run_deploy > "$T/out9b" 2>&1; then echo "FAIL install beside a serving mf exited 0"; fail=1; else echo "ok   install beside a serving mf exits non-zero"; fi
grep -q 'not a wicket standing program yet' "$T/out9b" && grep -q 'STANDING-PROGRAM.md' "$T/out9b" && echo "ok   it points to STANDING-PROGRAM.md" || { echo "FAIL 9b output: $(cat "$T/out9b")"; fail=1; }
check "9b installs and deploys nothing" "$(events | grep -c "^program " || true)" 0
[ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] && echo "ok   9b switches nothing" || { echo "FAIL 9b switched"; fail=1; }

# 9c. The old unit active, no run seen holding the name: same refusal.
reset_t
if UNIT_ACTIVE=1 NOHOLDER=1 PROG=none ROOM_MODE=ok run_deploy > "$T/out9c" 2>&1; then echo "FAIL install beside an active unit exited 0"; fail=1; else echo "ok   install beside an active unit exits non-zero"; fi
check "9c installs nothing" "$(events | grep -c "^program " || true)" 0

# 9d. MF_DEPLOY_INSTALL=1 is the explicit override.
reset_t
MF_DEPLOY_INSTALL=1 PROG=none ROOM_MODE=ok run_deploy > "$T/out9d" 2>&1 || { echo "FAIL forced install exited $?"; cat "$T/out9d"; fail=1; }
check "MF_DEPLOY_INSTALL=1 installs" "$(grep -c "^program install mf $SHA\$" "$T/log" || true)" 1

# 9e. A failing `wicket program list` is an error, not "not installed".
reset_t
if PROG=fail NOHOLDER=1 ROOM_MODE=ok run_deploy > "$T/out9e" 2>&1; then echo "FAIL failing program list exited 0"; fail=1; else echo "ok   a failing program list exits non-zero"; fi
grep -q "'sudo -n wicket program list' failed" "$T/out9e" && echo "ok   it says program list failed" || { echo "FAIL 9e output: $(cat "$T/out9e")"; fail=1; }
check "9e installs and deploys nothing" "$(events | grep -c "^program " || true)" 0

# 10. wicket refusing the manifest leaves mf serving, `current` and `deployed` unset, and exits 1.
reset_t
if REFUSE=1 ROOM_MODE=ok run_deploy > "$T/out10" 2>&1; then
  echo "FAIL a refused manifest exited 0"; fail=1
else
  echo "ok   a refused manifest exits non-zero"
fi
grep -q 'wicket refused the manifest' "$T/out10" && echo "ok   it says wicket refused it" || { echo "FAIL refused output: $(cat "$T/out10")"; fail=1; }
[ ! -e "$T/share/wicket/deployed" ] && [ ! -e "$T/share/wicket/current" ] && echo "ok   a refused manifest switches nothing" || { echo "FAIL refused manifest left current/deployed"; fail=1; }

# 12. sudo (mf-t9mo): `program install|deploy` need root, so deploy.sh runs them (and the list
# check) under `sudo -n`. Sudo refused before the switch: nothing is told, switched or deployed.
reset_t
if SUDO_REFUSE=1 ROOM_MODE=ok run_deploy > "$T/out12" 2>&1; then echo "FAIL deploy with sudo refused exited 0"; fail=1; else echo "ok   sudo refused: exits non-zero"; fi
grep -q "'sudo -n wicket program list' failed" "$T/out12" && echo "ok   sudo refused: says why" || { echo "FAIL 12 output: $(cat "$T/out12")"; fail=1; }
check "sudo refused: nothing deployed or installed" "$(events | grep -c "^program " || true)" 0
[ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] && echo "ok   sudo refused: switches nothing" || { echo "FAIL 12 switched"; fail=1; }
# A deploy goes through sudo: sg never sees a program command (the fake sg rejects any).
reset_t
ROOM_MODE=ok run_deploy > "$T/out12b" 2>&1 || { echo "FAIL sudo deploy exited $?"; cat "$T/out12b"; fail=1; }
check "a deploy runs through sudo" "$(grep -c "^program deploy mf $SHA\$" "$T/log" || true)" 1
check "the deploy is recorded" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
# A rollback goes through sudo too: the bad commit, then the previous one.
reset_t
ROOM_MODE=ok run_deploy > "$T/out12c" 2>&1 || { echo "FAIL first deploy exited $?"; fail=1; }
SHA=$SHA2 BAD_SHA=$SHA2 ROOM_MODE=ok run_deploy > "$T/out12d" 2>&1 && { echo "FAIL bad deploy exited 0"; fail=1; }
check "rollback through sudo" "$(grep '^program deploy mf' "$T/log" | tail -2 | tr '\n' ' ')" "program deploy mf $SHA2 program deploy mf $SHA "

# 13. MF_NODE (mf-43yd) goes to `sudo wicket program install --node=`: a name that an option parser
# could take for a flag (or any non-name) exits 1 before mf is told or anything is switched.
for bad in -x "-n evil" "Home1" "a b" 'a;b'; do
  reset_t
  if MF_NODE="$bad" PROG=none NOHOLDER=1 ROOM_MODE=ok run_deploy > "$T/out13" 2>&1; then echo "FAIL MF_NODE=$bad exited 0"; fail=1; else echo "ok   MF_NODE=$bad exits non-zero"; fi
  grep -q 'is not a node name' "$T/out13" || { echo "FAIL MF_NODE=$bad output: $(cat "$T/out13")"; fail=1; }
  check "MF_NODE=$bad installs nothing" "$(events | grep -c "^program " || true)" 0
  [ ! -e "$T/share/wicket/current" ] && [ ! -e "$T/share/wicket/deployed" ] || { echo "FAIL MF_NODE=$bad switched"; fail=1; }
done
reset_t
MF_NODE=home-2 PROG=none NOHOLDER=1 ROOM_MODE=ok run_deploy > "$T/out13b" 2>&1 || { echo "FAIL a plain MF_NODE exited $?"; cat "$T/out13b"; fail=1; }
check "a plain MF_NODE installs" "$(grep -c "^program install mf $SHA\$" "$T/log" || true)" 1

# (The window cases run on the test's own clock, see the fake date and sleep above. Each runs deploy.sh under env, because a variable set before a shell function call stays set in dash.)
# 14. Grouped deploys (mf-pvjf): at most one deploy per window; the newest commit of the window
# deploys; 'Deploy: now' deploys at once; the log (and next-deploy) say when and why it waits.
SHA3=2222222222222222222222222222222222222222
primed() { # a deploy of $1, $2 seconds ago
  mkdir -p "$T/share/wicket"; printf '%s\n' "$1" > "$T/share/wicket/deployed"; echo $(( $(date +%s) - $2 )) > "$T/share/wicket/deployed-at"
}
# 14a. Several merges inside the window: the older jobs find main moved and restart nothing; the
# newest one waits out the window and deploys alone.
reset_t
primed "$SHA2" 1797
env MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 MOVE_AT=2 MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14a" 2>&1 || { echo "FAIL a superseded waiting job exited $?"; cat "$T/out14a"; fail=1; }
grep -q "deploy: $SHA waits until .*the last deploy was at .*at most one deploy runs per 1800s" "$T/out14a" && echo "ok   a deploy inside the window says when and why it waits" || { echo "FAIL 14a wait output: $(cat "$T/out14a")"; fail=1; }
grep -q "main moved to $SHA3 while $SHA waited" "$T/out14a" && echo "ok   a waiting job leaves the deploy to the newer commit" || { echo "FAIL 14a moved output: $(cat "$T/out14a")"; fail=1; }
grep -q "^due [0-9]*\$" "$T/seen-next-deploy" 2>/dev/null && grep -q "^sha $SHA\$" "$T/seen-next-deploy" && echo "ok   next-deploy named the commit and its time while it waited" || { echo "FAIL 14a next-deploy: $(cat "$T/seen-next-deploy" 2>/dev/null)"; fail=1; }
[ ! -e "$T/share/wicket/next-deploy" ] && echo "ok   next-deploy is gone when the wait ends" || { echo "FAIL 14a next-deploy left"; fail=1; }
check "the superseded job restarts nothing" "$(events | grep -c "^program " || true)" 0
env SHA=$SHA3 MF_JOB=1 MF_SHA=$SHA3 MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14b" 2>&1 || { echo "FAIL the newest job exited $?"; cat "$T/out14b"; fail=1; }
check "several merges in the window: one deploy, of the newest commit" "$(grep '^program ' "$T/log" | tr '\n' ' ')" "program deploy mf $SHA3 "
check "the newest commit is recorded" "$(cat "$T/share/wicket/deployed")" "$SHA3"
grep -q 'the window is over; deploying' "$T/out14b" && echo "ok   the newest job waited out the window" || { echo "FAIL 14b output: $(cat "$T/out14b")"; fail=1; }
# 14a2. Main moves to a commit whose build isn't published (it failed): no deploy job will come for
# it, so the waiting job does not give way; it deploys its own commit when the window ends.
reset_t
primed "$SHA2" 1797
env UNBUILT=$SHA3 MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 MOVE_AT=2 MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14j" 2>&1 || { echo "FAIL a job beside an unbuilt newer commit exited $?"; cat "$T/out14j"; fail=1; }
grep -q "main moved to $SHA3 but its build isn't published; deploying $SHA" "$T/out14j" && echo "ok   it says main moved to an unbuilt commit and deploys its own" || { echo "FAIL 14a2 output: $(cat "$T/out14j")"; fail=1; }
check "an unbuilt newer commit: the waiting job still deploys its own commit" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
check "and it did not give way early" "$(grep -c 'takes over' "$T/out14j" || true)" 0

# 14b. A deploy records when it ran: a second one right after waits for the window.
primed "$SHA3" 5
rm -f "$T/lsremote"
env MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 MAIN_MOVED=1 MOVE_AT=2 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14c" 2>&1
grep -q 'waits until' "$T/out14c" && echo "ok   a deploy five seconds after the last one waits" || { echo "FAIL 14b output: $(cat "$T/out14c")"; fail=1; }
check "a deploy's time is written when it succeeds" "$([ -s "$T/share/wicket/deployed-at" ] && echo yes)" yes
# 14c. 'Deploy: now' deploys at once, inside the window.
reset_t
primed "$SHA2" 10
env LOG_MSG="$(printf 'mf-xxxx: fix\n\nDeploy: now')" MF_JOB=1 MF_SHA=$SHA MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14d" 2>&1 || { echo "FAIL an urgent deploy exited $?"; cat "$T/out14d"; fail=1; }
grep -q "says 'Deploy: now'; deploying at once" "$T/out14d" && echo "ok   an urgent commit says it deploys at once" || { echo "FAIL 14c output: $(cat "$T/out14d")"; fail=1; }
check "an urgent commit deploys inside the window" "$(cat "$T/share/wicket/deployed")" "$SHA"
# 14d. A message that only mentions it does not count; MF_DEPLOY_NOW=1 does.
reset_t
primed "$SHA2" 1797
env LOG_MSG='mentions Deploy: now in prose' MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 MOVE_AT=2 MF_DEPLOY_WINDOW_S=1800 MF_DEPLOY_WAIT_POLL_S=1 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14e" 2>&1 || true
grep -q 'waits until' "$T/out14e" && echo "ok   prose is not a trailer" || { echo "FAIL 14d output: $(cat "$T/out14e")"; fail=1; }
env MF_DEPLOY_NOW=1 MF_JOB=1 MF_SHA=$SHA MF_DEPLOY_WINDOW_S=1800 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14f" 2>&1 || { echo "FAIL MF_DEPLOY_NOW exited $?"; fail=1; }
check "MF_DEPLOY_NOW=1 deploys at once" "$(cat "$T/share/wicket/deployed")" "$SHA"
# 14e. Past the window, or the first deploy ever: no wait.
reset_t
primed "$SHA2" 1900
env MF_JOB=1 MF_SHA=$SHA MF_DEPLOY_WINDOW_S=1800 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14g" 2>&1 || { echo "FAIL a deploy past the window exited $?"; fail=1; }
check "a deploy past the window is at once" "$(cat "$T/share/wicket/deployed")/$(grep -c 'waits until' "$T/out14g" || true)" "$SHA/0"
reset_t
env MF_DEPLOY_WINDOW_S=1800 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out14h" 2>&1 || { echo "FAIL a first deploy exited $?"; fail=1; }
check "a first deploy is at once" "$(cat "$T/share/wicket/deployed")" "$SHA"
reset_t
if env MF_DEPLOY_WINDOW_S=x sh "$here/deploy.sh" > "$T/out14i" 2>&1; then echo "FAIL a bad window exited 0"; fail=1; else echo "ok   a bad window is rejected"; fi

# 15. wicket's hourly store collection (mf-9ycu): nothing is stopped while the UTC minute is in
# [MF_DEPLOY_STORE_FROM, MF_DEPLOY_STORE_TO). The test's clock is set to a minute of the hour.
at_minute() { h=$(( $(/bin/date +%s) / 3600 * 3600 )); echo $((h + $1 * 60 + ${2:-0})) > "$T/clock"; }
minute_of() { echo $(( ($(cat "$1") / 60) % 60 )); }
store() { env MF_DEPLOY_STORE_FROM=30 MF_DEPLOY_STORE_TO=46 MF_DEPLOY_STORE_POLL_S=30 "$@"; }
# 15a. Inside the window: it says so, waits until :46, and only then probes and deploys.
reset_t; at_minute 35
store ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15a" 2>&1 || { echo "FAIL a deploy in the store window exited $?"; cat "$T/out15a"; fail=1; }
check "it says it waits for wicket's store collection" "$(grep -c "deploy: waiting for wicket's hourly store collection (until :46 UTC)" "$T/out15a" || true)" 1
check "the room probe runs after the window" "$(minute_of "$T/probe-at")" 46
check "mf is deployed after the window" "$(minute_of "$T/deploy-at")" 46
check "the commit is deployed" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)" "$SHA"
# 15b. Outside it: no wait.
reset_t; at_minute 10
store ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15b" 2>&1 || { echo "FAIL a deploy outside the store window exited $?"; fail=1; }
check "outside the window it doesn't wait" "$(grep -c 'store collection' "$T/out15b" || true)/$(minute_of "$T/deploy-at")" "0/10"
# 15c. Waiting for room runs into the window: it waits again before stopping mf, CI's drain still
# leased (renewed each look), and turns the drain off at the end.
reset_t; at_minute 29 55
store ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=600 MF_DEPLOY_ROOM_POLL_S=10 MF_DEPLOY_ROOM_DRAIN_LEASE_S=300 sh "$here/deploy.sh" > "$T/out15c" 2>&1 || { echo "FAIL a room wait into the store window exited $?"; cat "$T/out15c"; fail=1; }
check "the probe that found room ran at :30" "$(minute_of "$T/probe-at")" 30
check "mf is deployed only after the window" "$(minute_of "$T/deploy-at")" 46
n=$(grep -c "^mf ci drain --for 300 --except microforge@$SHA\$" "$T/log" || true)
[ "$n" -ge 30 ] && echo "ok   CI's drain lease is renewed while it waits for the window ($n)" || { echo "FAIL drain renewals during the store wait: $n"; fail=1; }
check "the drain is turned off once, after the deploy" "$(grep -c '^mf ci drain --off$' "$T/log" || true)" 1
off=$(line 'mf ci drain --off' 1); dep=$(line "program deploy mf $SHA" 1)
[ -n "$off" ] && [ -n "$dep" ] && [ "$dep" -lt "$off" ] && echo "ok   deploy, then drain off" || { echo "FAIL order: $(events)"; fail=1; }
# 15d. A deploy job whose main moves on while it waits leaves the restart to the newer commit.
reset_t; at_minute 40
store MF_JOB=1 MF_SHA=$SHA MAIN_MOVED=1 MOVE_AT=3 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15d" 2>&1 || { echo "FAIL a superseded job in the store window exited $?"; cat "$T/out15d"; fail=1; }
grep -q "moved past $SHA while waiting for wicket's store collection; not restarting" "$T/out15d" && echo "ok   main moving on during the wait: not restarting" || { echo "FAIL 15d output: $(cat "$T/out15d")"; fail=1; }
check "the superseded job probes and restarts nothing" "$(events | grep -c '^probe$\|^program ' || true)" 0
# 15f. A window across the hour (50 to 10): at :55 it waits until :10 (mf-9ycu review), and says
# :10, not a minute past the hour's end.
reset_t; at_minute 55
env MF_DEPLOY_STORE_FROM=50 MF_DEPLOY_STORE_TO=10 MF_DEPLOY_STORE_POLL_S=30 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15f" 2>&1 || { echo "FAIL a deploy in a window across the hour exited $?"; cat "$T/out15f"; fail=1; }
check "a window across the hour waits and says until when" "$(grep -c 'store collection (until :10 UTC)' "$T/out15f" || true)" 1
check "a window across the hour deploys at its end" "$(minute_of "$T/deploy-at")" 10
reset_t; at_minute 30
env MF_DEPLOY_STORE_FROM=50 MF_DEPLOY_STORE_TO=10 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15g" 2>&1 || { echo "FAIL a deploy outside a window across the hour exited $?"; fail=1; }
check "outside a window across the hour: no wait" "$(grep -c 'store collection' "$T/out15g" || true)/$(minute_of "$T/deploy-at")" "0/30"
# 15g. The default window starts two minutes early, at :28, and ends at :46; a window to the hour (45 and 0) says :00.
reset_t; at_minute 28 10
env -u MF_DEPLOY_STORE_FROM -u MF_DEPLOY_STORE_TO MF_DEPLOY_STORE_POLL_S=30 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15h" 2>&1 || { echo "FAIL a deploy at :28 with the default window exited $?"; cat "$T/out15h"; fail=1; }
check "the default window holds a deploy at :28 until :46" "$(grep -c 'until :46 UTC' "$T/out15h" || true)/$(minute_of "$T/deploy-at")" "1/46"
reset_t; at_minute 50
env MF_DEPLOY_STORE_FROM=45 MF_DEPLOY_STORE_TO=0 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15i" 2>&1 || true
check "a window to the hour's end says :00" "$(grep -c 'until :00 UTC' "$T/out15i" || true)/$(minute_of "$T/deploy-at")" "1/0"
# 15h. A store poll longer than half the drain lease still renews the lease in time.
reset_t; at_minute 29 55
env MF_DEPLOY_STORE_FROM=30 MF_DEPLOY_STORE_TO=46 MF_DEPLOY_STORE_POLL_S=600 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=600 MF_DEPLOY_ROOM_POLL_S=10 MF_DEPLOY_ROOM_DRAIN_LEASE_S=120 sh "$here/deploy.sh" > "$T/out15j" 2>&1 || { echo "FAIL a long store poll exited $?"; cat "$T/out15j"; fail=1; }
n=$(grep -c "^mf ci drain --for 120 --except microforge@$SHA\$" "$T/log" || true)
[ "$n" -ge 16 ] && echo "ok   a long store poll is capped at half the lease ($n renewals)" || { echo "FAIL renewals with a long store poll: $n"; fail=1; }
# 15i. Leading zeros are decimal (08 is 8, not a bad octal number that ends the deploy mid-wait).
reset_t; at_minute 5
env MF_DEPLOY_STORE_FROM=00 MF_DEPLOY_STORE_TO=08 MF_DEPLOY_STORE_POLL_S=030 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out15k" 2>&1 || { echo "FAIL a window with leading zeros exited $?"; cat "$T/out15k"; fail=1; }
check "a window with leading zeros waits until :08 and deploys then" "$(grep -c 'until :08 UTC' "$T/out15k" || true)/$(minute_of "$T/deploy-at")" "1/8"
# 15e. A bad window or poll is rejected.
for bad in "MF_DEPLOY_STORE_FROM=x" "MF_DEPLOY_STORE_TO=60" "MF_DEPLOY_STORE_FROM=60" "MF_DEPLOY_STORE_FROM=-1" "MF_DEPLOY_STORE_POLL_S=0"; do
  reset_t
  if env "$bad" sh "$here/deploy.sh" > "$T/out15e" 2>&1; then echo "FAIL $bad exited 0"; fail=1
  elif grep -q "deploy: MF_DEPLOY_STORE_.* must be" "$T/out15e"; then echo "ok   $bad is rejected"
  else echo "FAIL $bad: $(cat "$T/out15e")"; fail=1; fi
done
/bin/date +%s > "$T/clock"

# 16. mf drops connections just after a restart (mf-g9fu, run 10591): a read of main that fails
# twice, then answers, deploys; so does a clone that fails twice. One that never answers gives up
# after MF_DEPLOY_FETCH_RETRY_S (120 s by default, on the test's clock), saying so.
reset_t; t0=$(cat "$T/clock")
env LSREMOTE_FAIL=2 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out16" 2>&1 || { echo "FAIL a read of main failing twice exited $?"; cat "$T/out16"; fail=1; }
check "a read of main that fails twice, then answers, deploys" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)/$(grep -c 'reading main from https://mf.test failed; again in' "$T/out16" || true)" "$SHA/2"
check "it waited 2 s, then 4 s" "$(( $(cat "$T/clock") - t0 ))" 6
reset_t
env CLONE_FAIL=2 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out16b" 2>&1 || { echo "FAIL a clone failing twice exited $?"; cat "$T/out16b"; fail=1; }
check "a clone that fails twice, then works, deploys" "$(cat "$T/share/wicket/deployed" 2>/dev/null || true)/$(grep -c "cloning microforge from https://mf.test failed; again in" "$T/out16b" || true)" "$SHA/2"
reset_t; t0=$(cat "$T/clock")
if env LSREMOTE_FAIL=99 ROOM_MODE=ok sh "$here/deploy.sh" > "$T/out16c" 2>&1; then echo "FAIL a forge that never answers exited 0"; fail=1; fi
check "a forge that never answers: no main, after 2+4+8+16+30+30+30 s" "$(grep -c 'the forge has no main for microforge (no answer for 120s)' "$T/out16c" || true)/$(( $(cat "$T/clock") - t0 ))/$(cat "$T/lsremote")" "1/120/8"
[ ! -e "$T/share/wicket/deployed" ] && echo "ok   nothing deployed when the forge never answers" || { echo "FAIL deployed with no main"; fail=1; }
# 16d. A deploy job whose forge stops answering after its first reads (here while it waited for
# room) fails, saying so: it isn't a main that moved past it, and nothing was deployed.
reset_t; t0=$(cat "$T/clock")
if MF_JOB=1 MF_SHA=$SHA LSREMOTE_FAIL_FROM=3 ROOM_MODE=once MF_DEPLOY_ROOM_WAIT_S=5 MF_DEPLOY_ROOM_POLL_S=1 run_deploy > "$T/out16d" 2>&1; then echo "FAIL a forge gone mid-deploy exited 0"; fail=1; else echo "ok   a forge gone mid-deploy exits non-zero"; fi
check "it says the forge didn't answer, not that main moved" "$(grep -c "the forge didn't answer for main for 120s; nothing deployed" "$T/out16d" || true)/$(grep -c 'moved past' "$T/out16d" || true)" "1/0"
check "a forge gone mid-deploy stops nothing and turns the drain off" "$(grep -c 'program deploy\|program install' "$T/log" || true)/$(grep -c '^mf ci drain --off$' "$T/log" || true)" "0/1"
/bin/date +%s > "$T/clock"

# 11. mf.yaml: the restart backoff is short for a forge, and the coordinators may reach forge.mf.
grep -Eq '^  restart: \{ min_wait: 5s, max_wait: 1m \}' "$here/mf.yaml" && echo "ok   mf.yaml sets a short restart backoff" || { echo "FAIL mf.yaml restart backoff"; fail=1; }
for z in wicket-coordinator microforge-coordinator footprint-coordinator ducat-coordinator; do
  grep -E '^  accept_from:' "$here/mf.yaml" | grep -q "\b$z\b" && echo "ok   mf.yaml accept_from has $z" || { echo "FAIL mf.yaml accept_from lacks $z"; fail=1; }
done
[ ! -e "$here/mf-wicket.service" ] && echo "ok   mf-wicket.service is gone" || { echo "FAIL mf-wicket.service still exists"; fail=1; }

exit "$fail"
