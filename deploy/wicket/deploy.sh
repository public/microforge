#!/bin/sh
# Deploy main to mf in wicket (mf-7b2.10): build main's commit as mf's wicket program (build.sh:
# a static mf), pin its digest in mf.yaml, switch the deployed directory to it, restart
# mf-wicket.service, and switch back if mf doesn't come back healthy over HTTPS.
# Needs MF_TOKEN or MF_TOKEN_FILE, MF_URL (mf's HTTPS address, e.g. https://home1.local) and
# MF_CA_FILE (its certificate). Deploys only a commit whose CI passed, nothing when that commit
# is already running, and restarts at once: the restarted mf adopts the CI job boxes still
# running, so it cuts no job off. mf-wicket-deploy.timer can run it every few minutes.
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

main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
[ -n "$main" ] || { echo "deploy: the forge has no main for $REPO" >&2; exit 1; }
if [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" = "$main" ]; then
  exit 0
fi


mkdir -p "$SHARE"
work=$SHARE/clone.src
rm -rf "$work"   # a killed run leaves its clone: git clone refuses an existing directory
git -c credential.helper="$helper" clone -q --branch main "$MF_URL/git/$REPO.git" "$work"
trap 'rm -rf "$work"' EXIT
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
trap 'rm -rf "$new.src"' EXIT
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

# No drain (Alex, 2026-12-12): a restarted mf adopts the job boxes still running (mf-vgm), so a deploy
# restarts at once; only a fetch box cut off mid-download is queued again. `mf ci drain` stays for
# maintenance by hand. A deploy job whose main has moved on leaves the restart to the newer one, so a
# restart never goes backwards.
if [ -n "${MF_JOB:-}" ]; then
  now_main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
  if [ "$now_main" != "$sha" ] || { [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" != "$sha" ] && git -C "$new.src" merge-base --is-ancestor "$sha" "$(cat "$SHARE/deployed")" 2>/dev/null; }; then
    echo "deploy: main or the deployed commit moved past $sha; not restarting" >&2
    exit 0
  fi
fi

# Room first (mf-wjg): before stopping the running mf, prove home1 can take another box of mf's
# own size beside it. That box runs a one-line program and exits 0; `wicket run` waits for the box
# to exit and returns 0 when it did. The old mf keeps serving when there is no room (the timer
# retries next tick, and a bounded deferral counter eventually fails loudly instead of deferring
# forever), and once there is room the old mf's freed slot plus the checked one leaves room for
# mf's successor even if another box (dev3 on 2026-12-12) takes a slot in the gap.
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
rc=0
timeout 180 sg wicket-operators -c "wicket run --workdir '$room' '$room/check.yaml'" > "$room/log" 2>&1 || rc=$?
if [ "$rc" != 0 ]; then
  # Wicket's scheduler refusals for want of room are the only deferral: any other failure (a
  # manifest wicket rejects, a down node, sg, the timeout) is a broken deploy and must show as one.
  if grep -Eqi 'no room (on this node|for the box)|no node of this tenant may take this box|no available node may take run|may start at most [0-9]+ boxes' "$room/log"; then
    max=${MF_DEPLOY_ROOM_DEFER_MAX:-3}
    n=$(cat "$SHARE/deploy-room-deferred" 2>/dev/null || echo 0)
    n=$((n + 1))
    if [ "$n" -gt "$max" ]; then
      echo "deploy: still no room on home1 for another $own_mem box beside mf after $max deferrals; not deploying (old mf still serving): $(tail -3 "$room/log" | tr '\n' ' ')" >&2
      rm -rf "$room"
      exit 1
    fi
    printf '%s\n' "$n" > "$SHARE/deploy-room-deferred"
    echo "deploy: no room on home1 for another $own_mem box beside mf right now (deferral $n/$max; old mf still serving; the timer retries): $(tail -3 "$room/log" | tr '\n' ' ')" >&2
    rm -rf "$room"
    exit 0
  fi
  echo "deploy: room check failed (exit $rc, not a no-room refusal); old mf still serving: $(tail -5 "$room/log" | tr '\n' ' ')" >&2
  rm -rf "$room"
  exit 1
fi
rm -rf "$room" "$SHARE/deploy-room-deferred"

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
