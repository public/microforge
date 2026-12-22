#!/bin/sh
# Restores Beads database dumps (mf-8i1.1): loads every beads/<db>.sql.gz (from a restored data
# root or a directory of dumps) into a fresh Dolt sql-server and starts one `bd serve` per
# database, each with its own bd workspace on 127.0.0.1. Leaves them running until killed; prints
# when ready and writes <new-root>/ready.
#
#   deploy/restore-beads.sh [--dolt <path>] [--bd <path>] [--dolt-port <port>]
#                           [--serve <db>=<port>]... [--no-bd] <dump-dir|restored-root> <new-root>
#
# --serve names which port each database's bd serve listens on (for Beads' --serve ports, such
# as wicket=8090); without any, each database gets 18090, 18091, ... in order. --bd defaults to
# bd on PATH; --no-bd restores only the Dolt server (for checking a dump where bd isn't
# installed). The new root must be missing or empty.
set -eu
# dolt reaches out from no box of ours (mf-bl5f: wicket denies it): no check for its latest release
# on GitHub, no usage events flushed, and (below) metrics.disabled in its global config.
export DOLT_DISABLE_VERSION_CHECKS=1 DOLT_DISABLE_EVENT_FLUSH=1
umask 077
usage="usage: $0 [--dolt <path>] [--bd <path>] [--dolt-port <port>] [--serve <db>=<port>]... [--no-bd] <dump-dir|restored-root> <new-root>"
dolt=${DOLT:-dolt}
bd=${BD:-bd}
dolt_port=3306
serve_specs=
no_bd=0
while [ $# -gt 0 ]; do
  case "$1" in
    --dolt) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; dolt=$2; shift 2 ;;
    --bd) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; bd=$2; shift 2 ;;
    --dolt-port) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; dolt_port=$2; shift 2 ;;
    --serve) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }; serve_specs="$serve_specs $2"; shift 2 ;;
    --no-bd) no_bd=1; shift ;;
    --) shift; break ;;
    -*) echo "restore-beads: unknown option $1" >&2; echo "$usage" >&2; exit 2 ;;
    *) break ;;
  esac
done
[ $# -eq 2 ] || { echo "$usage" >&2; exit 2; }
input=$1 root=$2
case "$dolt_port" in ''|*[!0-9]*) echo "restore-beads: --dolt-port must be a port number" >&2; exit 2 ;; esac
[ "$dolt_port" -ge 1 ] && [ "$dolt_port" -le 65535 ] || { echo "restore-beads: --dolt-port out of range" >&2; exit 2; }
for sv in $serve_specs; do
  case "$sv" in
    [a-z0-9]*=[1-9]*) ;;
    *) echo "restore-beads: --serve needs <db>=<port>, not $sv" >&2; exit 2 ;;
  esac
  case "${sv#*=}" in *[!0-9]*) echo "restore-beads: --serve needs <db>=<port>, not $sv" >&2; exit 2 ;; esac
  [ "${sv#*=}" -le 65535 ] || { echo "restore-beads: --serve port out of range: $sv" >&2; exit 2; }
done
if [ -e "$root" ] && [ -n "$(ls -A "$root" 2>/dev/null)" ]; then
  echo "restore-beads: $root is not empty" >&2
  exit 1
fi
have() {
  case "$1" in
    */*) [ -x "$1" ] ;;
    *) command -v "$1" >/dev/null 2>&1 ;;
  esac
}
[ "$dolt" != "" ] && have "$dolt" || { echo "restore-beads: no dolt at $dolt (pass --dolt <path>)" >&2; exit 1; }
# No usage metrics either: metrics.disabled in the global config of the HOME dolt runs with (mf-bl5f).
[ "$("$dolt" config --global --get metrics.disabled 2>/dev/null)" = true ] || {
  "$dolt" config --global --unset metrics.disabled >/dev/null 2>&1 || true
  "$dolt" config --global --add metrics.disabled true >/dev/null
}
command -v gzip >/dev/null 2>&1 || { echo "restore-beads: gzip is needed to decompress dumps" >&2; exit 1; }
if [ "$no_bd" = 0 ]; then
  [ "$bd" != "" ] && have "$bd" || { echo "restore-beads: no bd at $bd (pass --bd <path>, or --no-bd for the Dolt server only)" >&2; exit 1; }
  command -v curl >/dev/null 2>&1 || { echo "restore-beads: curl is needed to wait for bd serve" >&2; exit 1; }
fi
if [ -d "$input/beads" ]; then src=$input/beads; else src=$input; fi
[ -d "$src" ] || { echo "restore-beads: no dump directory at $src" >&2; exit 1; }
found=
for gz in "$src"/*.sql.gz; do [ -f "$gz" ] && found=1; done
[ -n "$found" ] || { echo "restore-beads: no *.sql.gz dumps in $src" >&2; exit 1; }

mkdir -p "$root/dolt-data" "$root/bd" "$root/logs"
# Mark every process we start so teardown can find descendants that daemonize into their own
# session (bd serve's `bd db-proxy-child --root <root>/...` does) and stop them by pid too.
BEADS_RESTORE_MARK=$root
export BEADS_RESTORE_MARK
children=
marked=
collect_marked() {
  marked=
  for d in /proc/[0-9]*; do
    pid=${d#/proc/}
    [ "$pid" != "$$" ] || continue
    [ -r "$d/environ" ] || continue
    if tr '\000' '\n' < "$d/environ" 2>/dev/null | grep -qxF "BEADS_RESTORE_MARK=$root"; then
      marked="$marked $pid"
    fi
  done
  return 0
}
stop_children() {
  collect_marked
  for p in $children $marked; do kill "$p" 2>/dev/null || true; done
  i=0
  while [ -n "$marked" ] && [ "$i" -lt 30 ]; do
    sleep 0.1
    collect_marked
    i=$((i + 1))
  done
  if [ -n "$marked" ] || [ -n "$children" ]; then
    for p in $children $marked; do kill -9 "$p" 2>/dev/null || true; done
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
  rm -f "$root/ready"
  stop_children
  if [ -n "$marked" ]; then
    echo "restore-beads: left processes behind:$marked" >&2
    if [ "$code" = 0 ]; then code=1; fi
  fi
  exit "$code"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

"$dolt" sql-server --data-dir="$root/dolt-data" -H 127.0.0.1 -P "$dolt_port" -l error >"$root/logs/dolt.log" 2>&1 &
dolt_pid=$!
children=$dolt_pid
dolt_ready=0
for i in $(seq 1 120); do
  if ! kill -0 "$dolt_pid" 2>/dev/null; then break; fi
  if "$dolt" --no-tls --host=127.0.0.1 --port="$dolt_port" -u root -p '' sql -q "select 1" >/dev/null 2>&1; then dolt_ready=1; break; fi
  sleep 0.2
done
if [ "$dolt_ready" = 0 ]; then
  echo "restore-beads: dolt sql-server did not answer on 127.0.0.1:$dolt_port" >&2
  sed 's/^/  /' "$root/logs/dolt.log" >&2 || true
  exit 1
fi

dbs=
for gz in "$src"/*.sql.gz; do
  [ -f "$gz" ] || continue
  db=$(basename "$gz" .sql.gz)
  case "$db" in
    ''|*[!a-z0-9._-]*) echo "restore-beads: bad dump name: $gz" >&2; exit 1 ;;
  esac
  load="$root/.load-$db.sql"
  if ! gzip -dc "$gz" > "$load"; then
    echo "restore-beads: $gz is not a readable gzip file" >&2
    rm -f "$load"
    exit 1
  fi
  if ! "$dolt" --no-tls --host=127.0.0.1 --port="$dolt_port" -u root -p '' sql -f "$load" >"$root/logs/load-$db.log" 2>&1; then
    echo "restore-beads: loading $gz into the fresh Dolt server failed:" >&2
    sed 's/^/  /' "$root/logs/load-$db.log" >&2 || true
    rm -f "$load"
    exit 1
  fi
  rm -f "$load"
  if ! "$dolt" --no-tls --host=127.0.0.1 --port="$dolt_port" -u root -p '' sql -q "select count(*) from \`$db\`.issues" >"$root/logs/check-$db.log" 2>&1; then
    echo "restore-beads: $db loaded but has no issues table (not a Beads database?)" >&2
    sed 's/^/  /' "$root/logs/check-$db.log" >&2 || true
    exit 1
  fi
  dbs="$dbs $db"
  echo "restore-beads: loaded $db into the fresh Dolt server"
done

if [ "$no_bd" = 0 ]; then
  if [ -z "$serve_specs" ]; then
    p=18090
    for db in $dbs; do serve_specs="$serve_specs $db=$p"; p=$((p + 1)); done
  else
    for sv in $serve_specs; do
      db=${sv%%=*}
      case " $dbs " in
        *" $db "*) ;;
        *) echo "restore-beads: --serve $sv names no restored database (restored:$dbs)" >&2; exit 1 ;;
      esac
    done
  fi
  for sv in $serve_specs; do
    db=${sv%%=*} port=${sv#*=}
    mkdir -p "$root/bd/$db/.beads"
    chmod 700 "$root/bd/$db/.beads"
    printf '{"database":"dolt","backend":"dolt","dolt_mode":"server","dolt_server_host":"127.0.0.1","dolt_server_port":%s,"dolt_server_user":"root","dolt_database":"%s","dolt_server_tls":false}\n' "$dolt_port" "$db" > "$root/bd/$db/.beads/metadata.json"
    ( cd "$root/bd/$db" && BEADS_DOLT_PASSWORD='' BEADS_DOLT_SERVER_HOST=127.0.0.1 BEADS_ACTOR="beads restore" DO_NOT_TRACK=1 \
        exec "$bd" serve --addr "127.0.0.1:$port" ) >"$root/logs/bd-$db.log" 2>&1 &
    pid=$!
    children="$children $pid"
    bd_ready=0
    for i in $(seq 1 150); do
      if ! kill -0 "$pid" 2>/dev/null; then break; fi
      if curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:$port/v0/beads/ready?limit=1" 2>/dev/null; then bd_ready=1; break; fi
      sleep 0.2
    done
    if [ "$bd_ready" = 0 ]; then
      echo "restore-beads: bd serve for $db did not become ready on 127.0.0.1:$port:" >&2
      sed 's/^/  /' "$root/logs/bd-$db.log" >&2 || true
      exit 1
    fi
    echo "restore-beads: bd serve $db: http://127.0.0.1:$port"
  done
fi
: > "$root/ready"
echo "restore-beads: restored $(echo $dbs | wc -w | tr -d ' ') database(s) into $root (dolt 127.0.0.1:$dolt_port); ready"
wait "$dolt_pid"
