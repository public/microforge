#!/bin/sh
# Deploy main to mf in wicket (mf-7b2.10): build main's commit as mf's wicket program (build.sh:
# a static mf), pin its digest in mf.yaml, switch the deployed directory to it, restart
# mf-wicket.service, and switch back if mf doesn't come back healthy over HTTPS.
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

new= work= room= drain_on=0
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

main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
[ -n "$main" ] || { echo "deploy: the forge has no main for $REPO" >&2; exit 1; }
if [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" = "$main" ]; then
  exit 0
fi


mkdir -p "$SHARE"
work=$SHARE/clone.src
rm -rf "$work"   # a killed run leaves its clone: git clone refuses an existing directory
git -c credential.helper="$helper" clone -q --branch main "$MF_URL/git/$REPO.git" "$work"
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
# backwards.
still_current() {
  [ -n "${MF_JOB:-}" ] || return 0
  now_main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
  [ "$now_main" = "$sha" ] || return 1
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
  limits: { memory: $own_mem, cpus: $own_cpus, timeout: 2m }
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
  if ! said=$(timeout 15 "$new/program/mf" ci drain --for "$lease_s" 2>&1); then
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
    if ! renewed=$(timeout 15 "$new/program/mf" ci drain --for "$lease_s" 2>&1); then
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

# Tell the running mf this restart is a deploy's (mf-zow), so its successor doesn't report a crash:
# a crash and a deploy look the same in mf-wicket's restart count. An mf from before that route
# answers 404, and that is only a line: the restarted mf then says the restart was no deploy's.
curl -fsS ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} -X POST -H "Authorization: Bearer $MF_TOKEN" \
  -H 'Content-Type: application/json' -d "{\"commit\":\"$sha\"}" "$MF_URL/api/serve/retiring" >/dev/null \
  || echo "deploy: the running mf wasn't told this restart is a deploy" >&2

# The run serving mf now: the holder of its zone's live public name. Stopping mf-wicket's
# `wicket run` doesn't end the box (wicket's reconciler keeps a program's run going without its
# supervisor), and a second mf can't start while it runs (zone anti-affinity): so stop the run
# itself, then start the new one, and count it up only once another run holds the name.
zone=$(sed -n '/^zone:/,/^[a-z]/s/^  name: *//p' "$new/mf.yaml" | head -1)
[ -n "$zone" ] || { echo "deploy: no zone.name in $new/mf.yaml" >&2; exit 1; }
serving() {
  sg wicket-operators -c "wicket names list --json" 2>/dev/null \
    | jq -r --arg z "$zone" '[.[] | select(.kind == "public" and .status == "live" and .owner.zone == $z) | .owner.holder // empty] | first // empty'
}
old_run=$(serving)

prev=$(readlink "$SHARE/current" 2>/dev/null || true)
ln -sfn "$new" "$SHARE/current.new" && mv -T "$SHARE/current.new" "$SHARE/current"
if [ -n "$old_run" ]; then
  sg wicket-operators -c "wicket stop $old_run" >/dev/null 2>&1 \
    || echo "deploy: wicket stop $old_run failed; restarting anyway" >&2
fi
systemctl --user restart mf-wicket

healthy() {
  for _ in $(seq 1 90); do
    now=$(serving)
    if [ -n "$now" ] && [ "$now" != "$old_run" ] \
      && curl -fs ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} "$MF_URL/livez" >/dev/null; then
      return 0
    fi
    sleep 2
  done
  return 1
}
if healthy; then
  printf '%s\n' "$sha" > "$SHARE/deployed.tmp" && mv "$SHARE/deployed.tmp" "$SHARE/deployed"
  rm -f "$SHARE/pending-since" "$SHARE/drain-gave-up"
  echo "deployed $sha ($digest)"
elif [ -n "$prev" ]; then
  echo "deploy: mf did not come back on $sha; switching back to $prev" >&2
  ln -sfn "$prev" "$SHARE/current.new" && mv -T "$SHARE/current.new" "$SHARE/current"
  bad=$(serving)
  [ -z "$bad" ] || sg wicket-operators -c "wicket stop $bad" >/dev/null 2>&1 || true
  systemctl --user restart mf-wicket
  exit 1
else
  echo "deploy: mf did not come back on $sha, and there is nothing to switch back to" >&2
  exit 1
fi
