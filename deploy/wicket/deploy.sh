#!/bin/sh
# Deploy main to mf in wicket (mf-7b2.10): build main's commit as mf's wicket program (build.sh:
# a static mf), pin its digest in mf.yaml, switch the deployed directory to it, restart
# mf-wicket.service, and switch back if mf doesn't come back healthy over HTTPS.
# Needs MF_TOKEN or MF_TOKEN_FILE, MF_URL (mf's HTTPS address, e.g. https://home1.local) and
# MF_CA_FILE (its certificate). Deploys only a commit whose CI passed, nothing when that commit
# is already running, and drains mf's CI before the restart so it cuts no run off, so
# mf-wicket-deploy.timer can run it every few minutes.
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

# A restart ends every CI job running in mf's children (theirs included: the Wicket session's
# runs). So a deploy waits its turn like a job (Alex, 2026-12-02): it drains in turn (mf-ils), so
# the commits queued before it still run, in their order, and those queued after it wait for the
# restarted mf, which takes them; then it waits for every run before its turn to end, up to
# MF_DEPLOY_DRAIN_S (100 min). One that times out gives its turn back and isn't tried again for
# MF_DEPLOY_REDRAIN_S (1 h), so CI isn't held back to back. A server that can't drain in turn
# drains whole (no new run starts) and waits the same way. MF_DEPLOY_FORCE=1 restarts at once.
age_of() { [ -f "$1" ] && echo $(( $(date +%s) - $(stat -c %Y "$1") )) || echo ""; }
if [ -z "${MF_DEPLOY_FORCE:-}" ]; then
  last=$(age_of "$SHARE/drain-gave-up")
  if [ -n "$last" ] && [ "$last" -lt "${MF_DEPLOY_REDRAIN_S:-3600}" ]; then
    echo "deploy: the last drain gave up ${last}s ago; not draining again yet (MF_DEPLOY_REDRAIN_S)" >&2
    exit 0
  fi
  echo "deploy: $sha takes its turn in CI's queue: $("$new/program/mf" ci drain --in-turn 2>&1)" >&2
  if ! "$new/program/mf" ci drain --in-turn --wait "${MF_DEPLOY_DRAIN_S:-6000}" ${MF_JOB:+--except "$REPO@$MF_SHA"} >&2; then
    "$new/program/mf" ci drain --off >/dev/null 2>&1 || true
    : > "$SHARE/drain-gave-up"
    echo "deploy: CI before its turn still running after ${MF_DEPLOY_DRAIN_S:-6000}s; trying $sha again later" >&2
    exit 0
  fi
  # A deploy job may have waited a long while: if main or what runs moved past it meanwhile, a
  # restart now would go backwards. Give the turn back and leave it to the newer one.
  if [ -n "${MF_JOB:-}" ]; then
    now_main=$(git -c credential.helper="$helper" ls-remote "$MF_URL/git/$REPO.git" refs/heads/main | cut -f1)
    if [ "$now_main" != "$sha" ] || { [ -f "$SHARE/deployed" ] && [ "$(cat "$SHARE/deployed")" != "$sha" ] && git -C "$new.src" merge-base --is-ancestor "$sha" "$(cat "$SHARE/deployed")" 2>/dev/null; }; then
      "$new/program/mf" ci drain --off >/dev/null 2>&1 || true
      echo "deploy: main or the deployed commit moved past $sha while it waited; not restarting" >&2
      exit 0
    fi
  fi
fi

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
      && curl -fs ${MF_CA_FILE:+--cacert "$MF_CA_FILE"} "$MF_URL/healthz" >/dev/null; then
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
