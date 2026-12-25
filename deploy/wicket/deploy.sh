#!/bin/sh
# Deploy main to mf in wicket (mf-7b2.10): build main's commit as mf's wicket program (build.sh:
# a static mf), pin its digest in mf.yaml, and put it in force as wicket's standing program mf
# (mf-mcc: `wicket program install` the first time, `wicket program deploy mf <manifest>` after;
# wicket keeps mf running itself, with restart { min_wait, max_wait } in mf.yaml). If mf doesn't
# come back healthy over HTTPS, the previous commit's manifest is deployed again (rollback).
# Needs MF_TOKEN or MF_TOKEN_FILE, MF_URL (mf's HTTPS address, e.g. https://home1.local) and
# MF_CA_FILE (its certificate). Deploys only a commit whose CI passed, nothing when that commit
# is already running, and restarts at once: the restarted mf adopts the CI job boxes still
# running, so it cuts no job off. On no room for its preflight box it leases CI's drain, renews it
# while it polls for room (bounded, 30 min by default), then turns it off however it ends; a
# killed deploy's lease lapses by itself. Main's deploy CI job runs it (there is no retry timer on
# home1; the next main deploy or a manual run retries a deploy that did not finish).
# MF_DEPLOY_PREPARE_ONLY=1: build and pin into $SHARE/<commit>, and switch nothing (the cutover's
# first step, and a check of a new commit).
set -eu
: "${MF_URL:?set MF_URL to mf's HTTPS address}"
REPO=${MF_DEPLOY_REPO:-microforge}
SHARE=${MF_SHARE:-$HOME/.local/share/microforge}/wicket
if [ -z "${MF_TOKEN:-}" ] && [ -n "${MF_TOKEN_FILE:-}" ]; then
  MF_TOKEN=$(cat "$MF_TOKEN_FILE")
fi
: "${MF_TOKEN:?set MF_TOKEN or MF_TOKEN_FILE}"
export MF_TOKEN MF_URL
[ -z "${MF_CA_FILE:-}" ] || export MF_CA_FILE GIT_SSL_CAINFO="$MF_CA_FILE"
helper='!f() { test "$1" = get || exit 0; echo username=mf; echo "password=$MF_TOKEN"; }; f'

new= work= room= drain_on=0 waiting=0
drain_off() {
  if [ "$drain_on" = 1 ]; then
    drain_on=0
    if [ -n "$new" ] && [ -x "$new/program/mf" ]; then
      timeout 15 "$new/program/mf" ci drain --off >/dev/null 2>&1 \
        || echo "deploy: turning CI's drain off failed; the next mf restart starts undrained" >&2
    fi
  fi
}
cleanup() {
  status=$?
  [ "$waiting" != 1 ] || rm -f "$SHARE/next-deploy"
  drain_off
  [ -z "${work:-}" ] || rm -rf "$work"
  [ -z "${new:-}" ] || rm -rf "$new.src"
  [ -z "${room:-}" ] || rm -rf "$room"
  return "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# The forge's main, read again while it fails (mf-g9fu): just after a restart mf drops connections
# (a reset, a 502) for a moment, and run 10591's deploy ended on its first read as "the forge has no
# main". Pauses double from 2 s up to 30 s, MF_DEPLOY_FETCH_RETRY_S (120) in all; empty if it never
# answers.
fetch_retry=${MF_DEPLOY_FETCH_RETRY_S:-120}
case "$fetch_retry" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_FETCH_RETRY_S must be seconds (0 or more)" >&2; exit 1 ;; esac
remote_main() {
  rm_pause=2 rm_waited=0
  while :; do
    rm_main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
    if [ -n "$rm_main" ]; then echo "$rm_main"; return 0; fi
    [ $((rm_waited + rm_pause)) -le "$fetch_retry" ] || return 0
    echo "deploy: reading main from $MF_URL failed; again in ${rm_pause}s" >&2
    sleep "$rm_pause"
    rm_waited=$((rm_waited + rm_pause))
    rm_pause=$((rm_pause * 2)); [ "$rm_pause" -le 30 ] || rm_pause=30
  done
}
# Its clone, the same way.
clone_main() {
  cl_pause=2 cl_waited=0
  while :; do
    rm -rf "$work"   # a killed or failed run leaves its clone: git clone refuses an existing directory
    if git -c credential.helper="$helper" clone -q --branch main "$MF_URL/git/$REPO.git" "$work"; then return 0; fi
    [ $((cl_waited + cl_pause)) -le "$fetch_retry" ] || return 1
    echo "deploy: cloning $REPO from $MF_URL failed; again in ${cl_pause}s" >&2
    sleep "$cl_pause"
    cl_waited=$((cl_waited + cl_pause))
    cl_pause=$((cl_pause * 2)); [ "$cl_pause" -le 30 ] || cl_pause=30
  done
}

main=$(remote_main)
[ -n "$main" ] || { echo "deploy: the forge has no main for $REPO (no answer for ${fetch_retry}s)" >&2; exit 1; }
if [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" = "$main" ]; then
  exit 0
fi


mkdir -p "$SHARE"
work=$SHARE/clone.src
clone_main || { echo "deploy: cloning $REPO failed for ${fetch_retry}s" >&2; exit 1; }
[ "$(git -C "$work" rev-parse HEAD)" = "$main" ] || { echo "deploy: main moved while cloning; next time" >&2; exit 0; }
# The newest commit on main whose build CI has published (mf-main <commit>): with steady merges,
# main's head is often still building, and waiting for it would chase main forever.
built() {
  curl -fsS ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} -H "Authorization: Bearer $MF_TOKEN" \
    "$MF_URL/api/repos/$REPO/packages/mf-main/$1" >/dev/null 2>&1
}
sha=
if [ -n "${MF_JOB:-}" ]; then
  # A deploy job of main's CI (mf-7b2.24): exactly its own commit, which its build published.
  # Main moved on: its newer commit's own deploy job deploys that, so this one restarts nothing.
  if [ "$main" != "$MF_SHA" ]; then
    echo "deploy: main is at $main now, past $MF_SHA; its own deploy job deploys it" >&2
    exit 0
  fi
  built "$MF_SHA" || { echo "deploy: $MF_SHA's build isn't published" >&2; exit 1; }
  if [ -f "$SHARE/deployed" ] && git -C "$work" merge-base --is-ancestor "$MF_SHA" "$(cat "$SHARE/deployed")" 2>/dev/null; then
    echo "deploy: $(cat "$SHARE/deployed") is deployed already, at or past $MF_SHA; nothing to do" >&2
    exit 0
  fi
  sha=$MF_SHA
else
  for c in $(git -C "$work" rev-list --first-parent -n 30 main); do
    if built "$c"; then sha=$c; break; fi
  done
fi
[ -n "$sha" ] || { echo "deploy: no build of main's last 30 commits is published yet; next time" >&2; exit 0; }
if [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" = "$sha" ]; then
  exit 0   # main's newer commits are still building
fi
[ "$sha" = "$main" ] || echo "deploy: main's head is still building; deploying $sha, its newest built commit" >&2

# Grouped deploys (mf-pvjf): every restart is a window of 502s for agents and the CI feed, so at most
# one deploy runs per MF_DEPLOY_WINDOW_S (30 min by default; 0 turns the wait off) since the last
# one. A deploy that is due too soon waits (the job holds its turn) and re-reads main every
# MF_DEPLOY_WAIT_POLL_S: when main has moved on, it leaves the deploy to the newer commit's own job,
# so the newest commit of the window is the one that deploys. A commit carrying the trailer
# 'Deploy: now' (any commit not yet deployed, up to this one) deploys at once, as does a run with
# MF_DEPLOY_NOW=1. $SHARE/next-deploy says what waits, until when, and why, while it waits.
# (b) a restart without a gap, once wicket offers ready-then-switch (wicket wk-cn0tq.3), would make
# the window unnecessary; until then this is the fix.
window=${MF_DEPLOY_WINDOW_S:-1800}
wait_poll=${MF_DEPLOY_WAIT_POLL_S:-30}
case "$window" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_WINDOW_S must be seconds (0 or more)" >&2; exit 1 ;; esac
case "$wait_poll" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_WAIT_POLL_S must be seconds (1 or more)" >&2; exit 1 ;; esac
[ "$wait_poll" -ge 1 ] || { echo "deploy: MF_DEPLOY_WAIT_POLL_S must be seconds (1 or more)" >&2; exit 1; }
# wicket's hourly store collection (mf-9ycu, until wicket fixes it): from about :30 to :44 UTC it
# holds wicket's reconcile pass, so a `wicket program deploy` then stops the old mf and can't start
# the new one, and the health check rolls back a good build (main 0ec898c, run 10585: stopped at
# 06:41:20Z, reconcile held until 06:44:19Z). So nothing is stopped while the UTC minute is in
# [MF_DEPLOY_STORE_FROM, MF_DEPLOY_STORE_TO): 28 and 46 by default, two minutes before :30 because
# `wicket program deploy` follows the last look by some seconds. Equal turns the wait off; FROM
# after TO is a window across the hour (50 and 10: :50 to :10; 45 and 0: :45 to the hour).
# MF_DEPLOY_STORE_POLL_S (30) apart it looks again. Leading zeros are dropped (08 is 8: dash's
# $((08)) is an illegal octal number). Remove this once wicket's collection no longer holds the
# reconcile pass.
store_from=${MF_DEPLOY_STORE_FROM:-28}
store_to=${MF_DEPLOY_STORE_TO:-46}
store_poll=${MF_DEPLOY_STORE_POLL_S:-30}
for v in "$store_from" "$store_to"; do
  case "$v" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_STORE_FROM and MF_DEPLOY_STORE_TO must be minutes (0 to 59)" >&2; exit 1 ;; esac
  [ "$v" -le 59 ] || { echo "deploy: MF_DEPLOY_STORE_FROM and MF_DEPLOY_STORE_TO must be minutes (0 to 59)" >&2; exit 1; }
done
case "$store_poll" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_STORE_POLL_S must be seconds (1 or more)" >&2; exit 1 ;; esac
[ "$store_poll" -ge 1 ] || { echo "deploy: MF_DEPLOY_STORE_POLL_S must be seconds (1 or more)" >&2; exit 1; }
# Decimal: drop leading zeros (all digits by now), so shell arithmetic doesn't read 08 as octal.
decimal() { d=${1#"${1%%[!0]*}"}; echo "${d:-0}"; }
store_from=$(decimal "$store_from") store_to=$(decimal "$store_to") store_poll=$(decimal "$store_poll")
urgent() {
  base=$(cat "$SHARE/deployed" 2>/dev/null || true)
  msgs=$(git -C "$work" log --format=%B "${base:-$sha}..$sha" 2>/dev/null) || msgs=
  [ -n "$msgs" ] || msgs=$(git -C "$work" log --format=%B -n 1 "$sha" 2>/dev/null || true)
  printf '%s\n' "$msgs" | grep -Eiq '^Deploy:[[:space:]]*now[[:space:]]*$'
}
if [ -z "${MF_DEPLOY_PREPARE_ONLY:-}" ] && [ -z "${MF_DEPLOY_NOW:-}" ] && [ "$window" -gt 0 ] \
  && [ -f "$SHARE/deployed-at" ]; then
  last=$(cat "$SHARE/deployed-at" 2>/dev/null || echo 0)
  case "$last" in ''|*[!0-9]*) last=0 ;; esac
  due=$((last + window))
  if [ "$(date +%s)" -lt "$due" ]; then
    if urgent; then
      echo "deploy: $sha says 'Deploy: now'; deploying at once, inside the ${window}s window of the last deploy" >&2
    else
      due_at=$(date -u -d "@$due" '+%Y-%m-%d %H:%MZ' 2>/dev/null || echo "epoch $due")
      why="the last deploy was at $(date -u -d "@$last" '+%H:%MZ' 2>/dev/null || echo "epoch $last"); at most one deploy runs per ${window}s so that agents and the CI feed see one restart, not one per merge. A commit with 'Deploy: now' in its message deploys at once"
      printf 'sha %s\ndue %s\nwhy %s\n' "$sha" "$due" "$why" > "$SHARE/next-deploy"
      waiting=1
      echo "deploy: $sha waits until $due_at: $why" >&2
      while [ "$(date +%s)" -lt "$due" ]; do
        left=$((due - $(date +%s)))
        pause=$wait_poll
        [ "$pause" -le "$left" ] || pause=$left
        sleep "$pause"
        now_main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
        # Give way only to a newer commit whose build is published: its deploy job exists only then
        # (deploy needs build), so a failed build there would otherwise leave nothing to deploy.
        if [ -n "$now_main" ] && [ "$now_main" != "$main" ] && built "$now_main"; then
          echo "deploy: main moved to $now_main while $sha waited for its window; the newer commit's own deploy takes over (it deploys at $due_at, or at once if urgent)" >&2
          exit 0
        fi
      done
      rm -f "$SHARE/next-deploy"; waiting=0
      if [ -n "${now_main:-}" ] && [ "$now_main" != "$main" ]; then
        echo "deploy: main moved to $now_main but its build isn't published; deploying $sha" >&2
      else
        echo "deploy: the window is over; deploying $sha" >&2
      fi
    fi
  fi
fi
git -C "$work" checkout -q --detach "$sha"
new=$SHARE/$sha
rm -rf "$new" "$new.src"
mv "$work" "$new.src"
# The program: the mf CI built for this commit beside mf-start, and mf.yaml with its digest pinned.
sg wicket-operators -c "sh '$new.src/deploy/wicket/build.sh' '$sha'" > "$new.src/build.log" 2>&1 \
  || { cat "$new.src/build.log" >&2; exit 1; }
# main only moves to commits whose CI passed; check this one anyway, with the mf just fetched.
# (A deploy job is part of its commit's run, which can't have passed yet: its build did.)
if [ -z "${MF_JOB:-}" ] && [ "$("$new.src/deploy/wicket/program/mf" -R "$REPO" --json commit "$sha" 2>/dev/null | jq -r '.ci.status // empty')" != pass ]; then
  echo "deploy: $sha has no passing CI note; not deploying" >&2
  exit 1
fi
digest=$(grep -Eo 'sha256:[0-9a-f]{64}' "$new.src/build.log" | tail -1)
[ -n "$digest" ] || { echo "deploy: build.sh printed no digest" >&2; exit 1; }
mkdir -p "$new"
cp -r "$new.src/deploy/wicket/program" "$new/program"
sed "s|^  # digest: sha256:.*|  digest: $digest|" "$new.src/deploy/wicket/mf.yaml" > "$new/mf.yaml"
grep -q "digest: $digest" "$new/mf.yaml" || { echo "deploy: couldn't pin the digest in mf.yaml" >&2; exit 1; }
install -m 755 "$new.src/deploy/wicket/deploy.sh" "$SHARE/deploy.sh"
if [ -n "${MF_DEPLOY_PREPARE_ONLY:-}" ]; then
  echo "prepared $new ($sha, $digest); nothing switched or restarted"
  exit 0
fi

# A deploy job whose main has moved on leaves the restart to the newer one, so a restart never goes
# backwards. A forge that doesn't answer (remote_main's retries) is no main moved on: the deploy
# fails, saying so, and the cleanup turns CI's drain off (mf-g9fu).
still_current() {
  [ -n "${MF_JOB:-}" ] || return 0
  now_main=$(remote_main)
  if [ -z "$now_main" ]; then
    echo "deploy: the forge didn't answer for main for ${fetch_retry}s; nothing deployed" >&2
    exit 1
  fi
  # Main past $sha counts only when that newer commit is built (its own deploy job then exists).
  if [ "$now_main" != "$sha" ] && built "$now_main"; then return 1; fi
  if [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" != "$sha" ] \
    && git -C "$new.src" merge-base --is-ancestor "$sha" "$(cat "$SHARE/deployed")" 2>/dev/null; then
    return 1
  fi
  return 0
}
if ! still_current; then
  echo "deploy: main or the deployed commit moved past $sha; not restarting" >&2
  exit 0
fi

# The UTC minute from the epoch (Unix time has no leap seconds), so a test's clock drives it too.
in_store_window() {
  m=$(( ($(date +%s) / 60) % 60 ))
  if [ "$store_from" -le "$store_to" ]; then
    [ "$m" -ge "$store_from" ] && [ "$m" -lt "$store_to" ]
  else
    # Across the hour: from FROM to :59, then :00 to TO.
    [ "$m" -ge "$store_from" ] || [ "$m" -lt "$store_to" ]
  fi
}
# Waits out wicket's store collection (above), keeping CI's drain leased when this deploy holds it.
# store_waited=1 when it waited, so the caller looks at main again.
store_waited=0
wait_store_window() {
  store_waited=0
  in_store_window || return 0
  store_waited=1
  echo "deploy: waiting for wicket's hourly store collection (until :$(printf '%02d' $((store_to % 60))) UTC), so the old mf isn't stopped while wicket can't start the new one" >&2
  # With CI drained, look at least twice a lease, so the lease never lapses between renewals.
  pause=$store_poll
  if [ "${drain_on:-0}" = 1 ] && [ "$pause" -gt $((lease_s / 2)) ]; then pause=$((lease_s / 2)); fi
  [ "$pause" -ge 1 ] || pause=1
  while in_store_window; do
    sleep "$pause"
    if [ "${drain_on:-0}" = 1 ]; then
      if ! renewed=$(timeout 15 "$new/program/mf" ci drain --for "$lease_s" --except "$except" 2>&1); then
        echo "deploy: renewing CI's drain lease failed while waiting for wicket's store collection; old mf still serving: $(printf '%s\n' "$renewed" | tail -3 | tr '\n' ' ')" >&2
        exit 1
      fi
    fi
  done
  echo "deploy: wicket's store collection window is over" >&2
}
# Before the room probe, so its answer is fresh when mf is stopped.
wait_store_window
if [ "$store_waited" = 1 ] && ! still_current; then
  echo "deploy: main or the deployed commit moved past $sha while waiting for wicket's store collection; not restarting" >&2
  exit 0
fi

# Room first (mf-wjg): before stopping the running mf, prove home1 can take another box of mf's
# own size beside it. That box runs a one-line program and exits 0; `wicket run` waits for the box
# to exit and returns 0 when it did. On no room, turn CI's drain on with a lease (`mf ci drain --for`,
# renewed before each probe: nothing new starts and the line offers nothing, while running boxes
# finish), then poll the probe as room frees: once it passes, the old mf's freed slot plus the
# checked one leaves room for mf's successor even if another box (dev3 on 2026-12-12) takes a slot
# in the gap. The wait is bounded (30 min by default; MF_DEPLOY_ROOM_WAIT_S,
# MF_DEPLOY_ROOM_POLL_S >= 1, MF_DEPLOY_ROOM_DRAIN_LEASE_S >= 1; a probe is capped by its 180 s
# timeout and the time left). The old mf keeps serving until the probe passes, and the drain is
# turned off however this script ends (cleanup runs on exit or signal); if the script is killed
# outright the lease lapses by itself. Any other probe failure is a broken deploy and exits 1.
own=$(sed -n '/^  own:/,/^  [a-zA-Z]/p' "$new/mf.yaml")
own_mem=$(printf '%s\n' "$own" | awk '/limits:/ { for (i=1;i<=NF;i++) if ($i == "memory:") { m=$(i+1); gsub(/[},]/,"",m); print m; exit } }')
own_cpus=$(printf '%s\n' "$own" | awk '/limits:/ { for (i=1;i<=NF;i++) if ($i == "cpus:") { c=$(i+1); gsub(/[},]/,"",c); print c; exit } }')
# What mf's own box reserves of the node's vCPUs (zone.own.limits cpus_reserve; mf-8wem): the probe box
# asks for the same, else it would look for room mf's own box doesn't need. Left out: its cpus.
own_cpus_reserve=$(printf '%s\n' "$own" | awk '/limits:/ { for (i=1;i<=NF;i++) if ($i == "cpus_reserve:") { c=$(i+1); gsub(/[},]/,"",c); print c; exit } }')
[ -n "$own_cpus_reserve" ] || own_cpus_reserve=$own_cpus
[ -n "$own_mem" ] && [ -n "$own_cpus" ] || { echo "deploy: no zone.own.limits memory/cpus in $new/mf.yaml" >&2; exit 1; }
room=$SHARE/deploy-room
rm -rf "$room"
mkdir -p "$room/prog"
: > "$room/prog/.keep"
cat > "$room/check.yaml" <<EOF
program:
  name: mf-deploy-room-check
  command: [sh, -c, "exit 0"]
  source: prog
placement:
  node_selector: { publish: "true" }
zone:
  name: mf-deploy-room-check
  limits: { memory: $own_mem, cpus: $own_cpus, cpus_reserve: $own_cpus_reserve, timeout: 2m }
EOF
probe_timeout=180
probe_room() {
  timeout "${probe_timeout:-180}" sg wicket-operators -c "wicket run --workdir '$room' '$room/check.yaml'" > "$room/log" 2>&1
}
no_room_refusal() {
  grep -Eqi 'no room (on this node|for the box)|no node of this tenant may take this box|no available node may take run|may start at most [0-9]+ boxes' "$room/log"
}
rc=0
probe_room || rc=$?
if [ "$rc" != 0 ]; then
  # Wicket's scheduler refusals for want of room are the only one this waits out: any other failure
  # (a manifest wicket rejects, a down node, sg, the timeout) is a broken deploy and must show as one.
  if ! no_room_refusal; then
    echo "deploy: room check failed (exit $rc, not a no-room refusal); old mf still serving: $(tail -5 "$room/log" | tr '\n' ' ')" >&2
    exit 1
  fi
  wait_s=${MF_DEPLOY_ROOM_WAIT_S:-1800}
  poll_s=${MF_DEPLOY_ROOM_POLL_S:-10}
  lease_s=${MF_DEPLOY_ROOM_DRAIN_LEASE_S:-300}
  case "$wait_s" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_ROOM_WAIT_S must be seconds (0 or more)" >&2; exit 1 ;; esac
  case "$poll_s" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_ROOM_POLL_S must be seconds (1 or more)" >&2; exit 1 ;; esac
  [ "$poll_s" -ge 1 ] || { echo "deploy: MF_DEPLOY_ROOM_POLL_S must be seconds (1 or more)" >&2; exit 1; }
  case "$lease_s" in ''|*[!0-9]*) echo "deploy: MF_DEPLOY_ROOM_DRAIN_LEASE_S must be seconds (1 or more)" >&2; exit 1 ;; esac
  [ "$lease_s" -ge 1 ] || { echo "deploy: MF_DEPLOY_ROOM_DRAIN_LEASE_S must be seconds (1 or more)" >&2; exit 1; }
  # A leased drain: if this deploy is killed before its cleanup, the lease runs out and CI goes on.
  # Its own run (main's, being deployed) goes through the drain, jobs and all (mf-ivaz).
  except="$REPO@${MF_SHA:-$sha}"
  if ! said=$(timeout 15 "$new/program/mf" ci drain --for "$lease_s" --except "$except" 2>&1); then
    echo "deploy: no room on home1 for another $own_mem box beside mf, and turning CI's drain on failed: $(printf '%s\n' "$said" | tail -3 | tr '\n' ' ')" >&2
    exit 1
  fi
  drain_on=1
  start=$(date +%s)
  deadline=$((start + wait_s))
  echo "deploy: no room on home1 for another $own_mem box beside mf right now; $said; waiting up to ${wait_s}s for room: $(tail -3 "$room/log" | tr '\n' ' ')" >&2
  room_ok=0
  while :; do
    now=$(date +%s)
    if [ "$now" -ge "$deadline" ]; then break; fi
    pause=$poll_s
    left=$((deadline - now))
    [ "$pause" -le "$left" ] || pause=$left
    sleep "$pause"
    now=$(date +%s)
    if [ "$now" -ge "$deadline" ]; then break; fi
    # Renew the drain lease before each probe (a probe can take up to 180 s).
    if ! renewed=$(timeout 15 "$new/program/mf" ci drain --for "$lease_s" --except "$except" 2>&1); then
      echo "deploy: renewing CI's drain lease failed while waiting for room; old mf still serving: $(printf '%s\n' "$renewed" | tail -3 | tr '\n' ' ')" >&2
      exit 1
    fi
    left=$((deadline - now))
    probe_timeout=180
    [ "$probe_timeout" -le "$left" ] || probe_timeout=$left
    rc=0
    probe_room || rc=$?
    probe_timeout=180
    if [ "$rc" = 0 ]; then
      room_ok=1
      break
    fi
    now=$(date +%s)
    if [ "$now" -ge "$deadline" ]; then break; fi
    if ! no_room_refusal; then
      echo "deploy: room check failed (exit $rc, not a no-room refusal) while waiting for room after draining CI; old mf still serving: $(tail -5 "$room/log" | tr '\n' ' ')" >&2
      exit 1
    fi
  done
  if [ "$room_ok" != 1 ]; then
    echo "deploy: still no room on home1 for another $own_mem box beside mf after ${wait_s}s waiting with CI drained; not deploying (old mf still serving; turning CI's drain off): $(tail -3 "$room/log" | tr '\n' ' ')" >&2
    exit 1
  fi
  elapsed=$(( $(date +%s) - start ))
  echo "deploy: room for another $own_mem box opened after ${elapsed}s waiting with CI drained; deploying $sha" >&2
fi
rm -rf "$room" "$SHARE/deploy-room-deferred"

# A deploy job may have waited for room: if main or what runs moved past it, leave the restart to
# the newer one and let the cleanup turn the drain off.
if ! still_current; then
  echo "deploy: main or the deployed commit moved past $sha while waiting for room; not restarting" >&2
  exit 0
fi
# Waiting for room may have run into wicket's store collection: wait again (CI's drain, if on,
# stays leased), right before the old mf is stopped.
wait_store_window
if [ "$store_waited" = 1 ] && ! still_current; then
  echo "deploy: main or the deployed commit moved past $sha while waiting for wicket's store collection; not restarting" >&2
  exit 0
fi

# The run serving mf now: the holder of its zone's live public name. `wicket program deploy` asks
# that run to stop and starts the new one once it has ended (wicket keeps mf running itself, a
# standing program: no systemd unit), so count the deploy up only once another run holds the name.
zone=$(sed -n '/^zone:/,/^[a-z]/s/^  name: *//p' "$new/mf.yaml" | head -1)
[ -n "$zone" ] || { echo "deploy: no zone.name in $new/mf.yaml" >&2; exit 1; }
serving() {
  sg wicket-operators -c "wicket names list --json" 2>/dev/null \
    | jq -r --arg z "$zone" '[.[] | select(.kind == "public" and .status == "live" and .owner.zone == $z) | .owner.holder // empty] | first // empty'
}
old_run=$(serving)
# Is mf installed as a standing program? 0 yes, 1 no, 2 wicket's list failed (an error, never "no").
installed() {
  out=$(sudo -n wicket program list --json 2>/dev/null) || return 2
  printf '%s' "$out" | jq -e 'any(.. | objects; .name? == "mf")' >/dev/null 2>&1
}
# Put a manifest in force: `wicket program deploy` once mf is installed. Installing is the cutover's
# (STANDING-PROGRAM.md): deploy.sh refuses it below while anything else serves mf. `program install`
# and `deploy` are privileged in wicketd (policy.rs: Forward(Privileged)), so they need root: these
# two commands, and the list check below, run under `sudo -n` (mf-t9mo; Alex approved it); the
# manifest path is an argument, never put through a shell. Everything else stays under
# `sg wicket-operators`.
put_in_force() {
  if [ "$2" = install ]; then
    sudo -n wicket program install "--node=${MF_NODE:-home1}" "$1/mf.yaml"
  else
    sudo -n wicket program deploy mf "$1/mf.yaml"
  fi
}
# Guard, before mf is told anything: the node name goes to `sudo wicket program install --node`, so
# it must be a plain name, never something an option parser could read as a flag (mf-43yd).
case "${MF_NODE:-home1}" in
  ''|[!a-z0-9]*|*[!a-z0-9-]*)
    echo "deploy: MF_NODE ${MF_NODE:-} is not a node name (lowercase letters, digits and '-', not starting with '-'); nothing switched" >&2
    exit 1 ;;
esac
# Guard, before mf is told anything: never install beside a live mf (two supervisors).
mode=deploy
rc=0
installed || rc=$?
if [ "$rc" = 2 ]; then
  echo "deploy: 'sudo -n wicket program list' failed (is sudo allowed for this user without a password?); not guessing whether mf is installed; nothing switched" >&2
  exit 1
elif [ "$rc" = 1 ]; then
  unit_active=0
  if command -v systemctl >/dev/null 2>&1 && systemctl --user is-active --quiet mf-wicket 2>/dev/null; then unit_active=1; fi
  if [ "${MF_DEPLOY_INSTALL:-}" != 1 ] && { [ -n "$old_run" ] || [ "$unit_active" = 1 ]; }; then
    echo "deploy: mf is not a wicket standing program yet and something else serves it (run '${old_run:-}', unit active: $unit_active); not installing beside it. The cutover is by hand: deploy/wicket/STANDING-PROGRAM.md; nothing switched" >&2
    exit 1
  fi
  mode=install
fi

# Tell the running mf this restart is a deploy's (mf-zow), so its successor doesn't report a crash:
# a crash and a deploy look the same in wicket's restart count. An mf from before that route
# answers 404, and that is only a line: the restarted mf then says the restart was no deploy's.
curl -fsS ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} -X POST -H "Authorization: Bearer $MF_TOKEN" \
  -H 'Content-Type: application/json' -d "{\"commit\":\"$sha\"}" "$MF_URL/api/serve/retiring" >/dev/null \
  || echo "deploy: the running mf wasn't told this restart is a deploy" >&2

# Up when another run than $1 holds the public name and /livez answers. Bounded:
# MF_DEPLOY_HEALTH_TRIES (90) polls MF_DEPLOY_HEALTH_POLL_S (2) apart.
healthy() {
  tries=${MF_DEPLOY_HEALTH_TRIES:-90}
  while [ "$tries" -gt 0 ]; do
    now=$(serving)
    if [ -n "$now" ] && [ "$now" != "$1" ] \
      && curl -fs ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} "$MF_URL/livez" >/dev/null; then
      return 0
    fi
    tries=$((tries - 1))
    [ "$tries" -le 0 ] || sleep "${MF_DEPLOY_HEALTH_POLL_S:-2}"
  done
  return 1
}

# `current` names the directory whose manifest is deployed: the rollback target of the next deploy.
prev=$(readlink "$SHARE/current" 2>/dev/null || true)
ln -sfn "$new" "$SHARE/current.new" && mv -T "$SHARE/current.new" "$SHARE/current"
if ! put_in_force "$new" "$mode"; then
  echo "deploy: wicket refused the manifest of $sha; the running mf is untouched" >&2
  if [ -n "$prev" ]; then ln -sfn "$prev" "$SHARE/current.new" && mv -T "$SHARE/current.new" "$SHARE/current"; else rm -f "$SHARE/current"; fi
  exit 1
fi

if healthy "$old_run"; then
  printf '%s\n' "$sha" > "$SHARE/deployed.tmp" && mv "$SHARE/deployed.tmp" "$SHARE/deployed"
  date +%s > "$SHARE/deployed-at"
  rm -f "$SHARE/pending-since" "$SHARE/drain-gave-up"
  echo "deployed $sha ($digest)"
elif [ -n "$prev" ] && [ -f "$prev/mf.yaml" ]; then
  # Rollback: deploy the previous commit's manifest (its pinned digest and program/ stay in $prev),
  # and wait for it to hold the name. A rollback that fails too is said loudly.
  echo "deploy: mf did not come back on $sha; deploying $prev's manifest again" >&2
  ln -sfn "$prev" "$SHARE/current.new" && mv -T "$SHARE/current.new" "$SHARE/current"
  bad=$(serving)
  if put_in_force "$prev" deploy && healthy "$bad"; then
    echo "deploy: rolled back to $prev; $sha is not deployed" >&2
  else
    echo "deploy: the rollback to $prev did not bring mf back either; wicket program list / wicket program restart mf" >&2
  fi
  exit 1
else
  echo "deploy: mf did not come back on $sha, and there is nothing to deploy back to" >&2
  exit 1
fi
