#!/bin/sh
# Round-trip check for the nightly Beads dumps (mf-8i1.1): load a real Beads SQL fixture (schema
# v74, two issues and two comments on brt-a1) into a Dolt sql-server, run beads-dump
# while it is live, restore the compressed dump into a fresh Dolt server with restore-beads.sh,
# and check the issue count and brt-a1's comments through both SQL and bd serve. bd serve is
# checked wherever bd is installed; the CI image doesn't carry bd, so there the SQL half of the
# round trip is checked and the bd serve half is skipped with a line saying so.
set -eu
# dolt reaches out from no box of ours (mf-bl5f: wicket denies it): no check for its latest release
# on GitHub, no usage events flushed, and (below) metrics.disabled in its global config.
export DOLT_DISABLE_VERSION_CHECKS=1 DOLT_DISABLE_EVENT_FLUSH=1
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
# dolt: DOLT, else the one on PATH (the CI image carries 2.7.7, mf-bl5f), else the copy the repo
# still holds until the CI image with dolt is pinned (mf-bl5f's second step removes it).
dolt=${DOLT:-$(command -v dolt 2>/dev/null || true)}
if [ -z "$dolt" ] && [ -x "$repo/deploy/wicket/beads/program/dolt" ]; then dolt=$repo/deploy/wicket/beads/program/dolt; fi
bd=${BD:-}
if [ -z "$bd" ]; then bd=$(command -v bd 2>/dev/null || true); fi
[ -n "$dolt" ] && [ -x "$dolt" ] || { echo "test-restore: no dolt: ${DOLT:+DOLT=$DOLT is not executable, and }none on PATH; set DOLT=<path> or put dolt 2.7.7 on PATH" >&2; exit 1; }
command -v gzip >/dev/null 2>&1 || { echo "test-restore: no gzip" >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "test-restore: no curl" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "test-restore: no python3 to pick free ports" >&2; exit 1; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/beads-restore-test.XXXXXX")
# dolt reads its global config from $HOME; the CI image sets HOME to a directory it never makes.
HOME="$tmp/home"
export HOME
mkdir -p "$HOME"
# No usage metrics either: metrics.disabled in the global config of the HOME dolt runs with (mf-bl5f).
[ "$("$dolt" config --global --get metrics.disabled 2>/dev/null)" = true ] || {
  "$dolt" config --global --unset metrics.disabled >/dev/null 2>&1 || true
  "$dolt" config --global --add metrics.disabled true >/dev/null
}
# Mark everything these tests start (live dolt, restore-beads.sh, bd serve and its daemonized
# bd db-proxy-child) so teardown stops every one by pid and waits before removing the directory.
BEADS_RESTORE_TEST_TMP=$tmp
export BEADS_RESTORE_TEST_TMP
pids=
marked=
collect_marked() {
  marked=
  for d in /proc/[0-9]*; do
    pid=${d#/proc/}
    [ "$pid" != "$$" ] || continue
    [ -r "$d/environ" ] || continue
    if tr '\000' '\n' < "$d/environ" 2>/dev/null | grep -qxF "BEADS_RESTORE_TEST_TMP=$tmp"; then
      marked="$marked $pid"
    fi
  done
  return 0
}
stop_children() {
  collect_marked
  for p in $pids $marked; do kill "$p" 2>/dev/null || true; done
  i=0
  while [ -n "$marked" ] && [ "$i" -lt 30 ]; do
    sleep 0.1
    collect_marked
    i=$((i + 1))
  done
  if [ -n "$marked" ] || [ -n "$pids" ]; then
    for p in $pids $marked; do kill -9 "$p" 2>/dev/null || true; done
  fi
  wait 2>/dev/null || true
  i=0
  while [ -n "$marked" ] && [ "$i" -lt 30 ]; do
    collect_marked
    [ -n "$marked" ] || break
    sleep 0.1
    collect_marked
    i=$((i + 1))
  done
  collect_marked
  return 0
}
cleanup() {
  code=$?
  trap - EXIT HUP INT TERM
  rm -f "$tmp/restored/ready" 2>/dev/null || true
  stop_children
  if [ -n "$marked" ]; then
    echo "test-restore: left bd/dolt processes behind:$marked" >&2
    if [ "$code" = 0 ]; then code=1; fi
  fi
  if ! rm -rf "$tmp"; then
    echo "test-restore: could not remove $tmp" >&2
    if [ "$code" = 0 ]; then code=1; fi
  fi
  exit "$code"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

ports=$(python3 -c 'import socket; ss=[socket.socket() for _ in range(3)]; [s.bind(("127.0.0.1", 0)) for s in ss]; print(" ".join(str(s.getsockname()[1]) for s in ss))')
p_live=$(printf '%s\n' "$ports" | cut -d' ' -f1)
p_restore=$(printf '%s\n' "$ports" | cut -d' ' -f2)
p_bd=$(printf '%s\n' "$ports" | cut -d' ' -f3)
doltsql() { port=$1; shift; "$dolt" --no-tls --host=127.0.0.1 --port="$port" -u root -p '' sql "$@"; }
wait_dolt() {
  port=$1
  for i in $(seq 1 150); do
    if doltsql "$port" -q "select 1" >/dev/null 2>&1; then return 0; fi
    sleep 0.2
  done
  return 1
}

# The source Beads database on a live Dolt sql-server, as the Beads box holds it.
mkdir -p "$tmp/live/data"
"$dolt" sql-server --data-dir="$tmp/live/data" -H 127.0.0.1 -P "$p_live" -l error >"$tmp/live-dolt.log" 2>&1 &
pids="$pids $!"
wait_dolt "$p_live" || { echo "test-restore: live dolt did not start" >&2; cat "$tmp/live-dolt.log" >&2; exit 1; }
doltsql "$p_live" -f "$here/test-fixture.sql" >"$tmp/load-fixture.log" 2>&1 || {
  echo "test-restore: loading the Beads fixture failed" >&2; cat "$tmp/load-fixture.log" >&2; exit 1; }

# The nightly dump: dolt dump of the live database, gzipped (and uploaded to mf in production).
"$here/program/beads-dump" --dolt "$dolt" --data "$tmp/live/data" --out "$tmp/dumps" brt
[ -s "$tmp/dumps/brt.sql.gz" ] || { echo "test-restore: beads-dump made no brt.sql.gz" >&2; exit 1; }
gzip -t "$tmp/dumps/brt.sql.gz" || { echo "test-restore: beads-dump's output is not gzip" >&2; exit 1; }

# Restore into a fresh root: a new Dolt server and, when bd is installed, bd serve for brt.
if [ -n "$bd" ] && [ -x "$bd" ]; then
  set -- "$repo/deploy/restore-beads.sh" --dolt "$dolt" --bd "$bd" --dolt-port "$p_restore" --serve "brt=$p_bd" "$tmp/dumps" "$tmp/restored"
  with_bd=1
else
  echo "SKIP: no bd on PATH; checking the dump round trip through Dolt SQL only (bd serve is checked where bd is installed)" >&2
  set -- "$repo/deploy/restore-beads.sh" --dolt "$dolt" --no-bd --dolt-port "$p_restore" "$tmp/dumps" "$tmp/restored"
  with_bd=0
fi
"$@" >"$tmp/restore.log" 2>&1 &
restore_pid=$!
pids="$pids $restore_pid"
for i in $(seq 1 300); do
  [ -f "$tmp/restored/ready" ] && break
  if ! kill -0 "$restore_pid" 2>/dev/null; then
    echo "test-restore: restore-beads.sh exited before ready" >&2
    cat "$tmp/restore.log" >&2
    exit 1
  fi
  sleep 0.2
done
if [ ! -f "$tmp/restored/ready" ]; then
  echo "test-restore: restore-beads.sh did not become ready" >&2
  cat "$tmp/restore.log" >&2
  exit 1
fi

# The restored fresh Dolt server has the fixture's issue count and brt-a1's comments.
count=$(doltsql "$p_restore" -q "select count(*) as issues from brt.issues" 2>&1) || {
  echo "test-restore: querying restored issues failed: $count" >&2; exit 1; }
printf '%s\n' "$count" | grep -qE '\| *2 *\|' || {
  echo "test-restore: restored issue count is not 2:" >&2; printf '%s\n' "$count" >&2; exit 1; }
comments=$(doltsql "$p_restore" -q "select text from brt.comments where issue_id='brt-a1' order by created_at" 2>&1) || {
  echo "test-restore: querying restored comments failed: $comments" >&2; exit 1; }
for text in 'first restore comment' 'second restore comment'; do
  printf '%s\n' "$comments" | grep -q "$text" || {
    echo "test-restore: restored comments are missing '$text':" >&2; printf '%s\n' "$comments" >&2; exit 1; }
done

if [ "$with_bd" = 1 ]; then
  stats=$(curl -fsS "http://127.0.0.1:$p_bd/v0/beads/stats") || {
    echo "test-restore: bd serve stats failed" >&2; cat "$tmp/restore.log" >&2; exit 1; }
  printf '%s' "$stats" | grep -q '"total_issues":2' || {
    echo "test-restore: bd serve issue count is not 2: $stats" >&2; exit 1; }
  issue=$(curl -fsS "http://127.0.0.1:$p_bd/v0/beads/issues/brt-a1?include_comments=1") || {
    echo "test-restore: bd serve getIssue failed" >&2; exit 1; }
  printf '%s' "$issue" | grep -q '"comment_count":2' || {
    echo "test-restore: bd serve comment count is not 2: $issue" >&2; exit 1; }
  for text in '"text":"first restore comment"' '"text":"second restore comment"'; do
    printf '%s' "$issue" | grep -q "$text" || {
      echo "test-restore: bd serve issue comments are missing $text: $issue" >&2; exit 1; }
  done
  other=$(curl -fsS "http://127.0.0.1:$p_bd/v0/beads/issues/brt-a2") || {
    echo "test-restore: bd serve getIssue brt-a2 failed" >&2; exit 1; }
  printf '%s' "$other" | grep -q '"title":"Second restore test issue"' || {
    echo "test-restore: bd serve second issue mismatch: $other" >&2; exit 1; }
  echo "test-restore: dump and restore round trip checked: 2 issues, brt-a1 comments via SQL and bd serve"
else
  echo "test-restore: dump and restore round trip checked: 2 issues, brt-a1 comments via SQL"
fi
