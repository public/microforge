#!/bin/sh
# Tests beads-start makes no git or dolt push/pull/clone (mf-8i1.2): runs a copy of the script
# against a temporary data directory with fake dolt, git, curl and a fast sleep, so its 10-minute
# background loop runs several times. Also checks a missing database fails loudly without touching
# git or dolt.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/beads-no-push.XXXXXX")
trap 'rm -rf "$T"' EXIT
fail=0
mkdir -p "$T/bin" "$T/data/brt/.dolt"
printf 'pw\n' > "$T/secret"
export EVENTS="$T/events"
: > "$EVENTS"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')
REAL_SLEEP=$(command -v sleep)
export PORT REAL_SLEEP

cat > "$T/bin/dolt" <<'DOLT'
#!/bin/sh
printf 'dolt %s\n' "$*" >> "$EVENTS"
case "${1:-}" in
  sql-server)
    exec python3 -c 'import socket, sys, time
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(5); time.sleep(60)' "$PORT" ;;
  *) exit 0 ;;
esac
DOLT
cat > "$T/bin/git" <<'GIT'
#!/bin/sh
printf 'git %s\n' "$*" >> "$EVENTS"
exit 0
GIT
cat > "$T/bin/curl" <<'CURL'
#!/bin/sh
printf 'curl %s\n' "$*" >> "$EVENTS"
exit 0
CURL
cat > "$T/bin/sleep" <<'SLEEP'
#!/bin/sh
printf 'sleep %s\n' "$*" >> "$EVENTS"
case "${1:-}" in
  600) exec "$REAL_SLEEP" 0.05 ;;
  *) exec "$REAL_SLEEP" 0.01 ;;
esac
SLEEP
chmod +x "$T/bin/dolt" "$T/bin/git" "$T/bin/curl" "$T/bin/sleep"

sed \
  -e "s|^D=/volumes/beads$|D=$T/data|" \
  -e "s|/workspace/dolt|$T/bin/dolt|g" \
  -e "s|/workspace/bd|$T/bin/bd|g" \
  -e "s|/run/secrets/beads-dolt-password|$T/secret|g" \
  -e "s|/run/secrets/beads-dolt-tls-key|$T/no-tls-key|g" \
  -e "s|/workspace/tls-cert.pem|$T/no-tls-cert|g" \
  -e "s|/workspace/tls-ca.pem|$T/no-tls-ca|g" \
  -e "s|/run/secrets/beads-http-tokens|$T/no-http-tokens|g" \
  -e "s|/workspace/beads-front.js|$T/no-front|g" \
  -e "s|/workspace/b9s|$T/no-b9s|g" \
  -e "s|/workspace/scotty/server.js|$T/no-scotty-server|g" \
  -e "s|/workspace/scotty|$T/no-scotty-dir|g" \
  -e "s|/workspace/beads-dump|$T/bin/beads-dump|g" \
  -e "s|3306|$PORT|g" \
  "$here/program/beads-start" > "$T/beads-start"

# Run the copy in its own process group, let the background loop run a few times, then stop it.
PATH="$T/bin:$PATH" python3 - "$T/beads-start" "$T/out" "$T/err" <<'PY'
import os, signal, subprocess, sys, time
script, out, err = sys.argv[1:4]
with open(out, "wb") as o, open(err, "wb") as e:
    p = subprocess.Popen(["bash", script, "--db", "brt"], stdout=o, stderr=e, start_new_session=True)
    deadline = time.time() + 6
    events = os.environ["EVENTS"]
    while time.time() < deadline and p.poll() is None:
        try:
            text = open(events, encoding="utf-8", errors="replace").read()
        except OSError:
            text = ""
        if "dolt sql-server" in text and text.count("sleep 600\n") >= 2:
            break
        time.sleep(0.05)
    try:
        os.killpg(p.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        p.wait(timeout=3)
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        p.wait()
PY

grep -q '^dolt sql-server ' "$EVENTS" && echo "ok   beads-start started its dolt server" || { echo "FAIL no dolt sql-server: $(cat "$T/err")"; fail=1; }
grep -q 'beads-start: serving brt' "$T/err" && echo "ok   it reached serving" || { echo "FAIL did not reach serving: $(cat "$T/err")"; fail=1; }
[ "$(grep -c '^sleep 600$' "$EVENTS" || true)" -ge 2 ] && echo "ok   the background loop ran several times" || { echo "FAIL background loop did not run: $(cat "$EVENTS")"; fail=1; }
if grep -q '^git ' "$EVENTS"; then
  echo "FAIL beads-start invoked git: $(grep '^git ' "$EVENTS")"; fail=1
else
  echo "ok   beads-start invoked no git"
fi
if grep -Eq 'dolt_(push|pull|commit)|^dolt (clone|fetch|pull|push|remote)( |$)' "$EVENTS"; then
  echo "FAIL beads-start invoked dolt sync/push: $(grep -E 'dolt_(push|pull|commit)|^dolt (clone|fetch|pull|push|remote)( |$)' "$EVENTS")"; fail=1
else
  echo "ok   beads-start made no dolt clone/pull/push/commit"
fi

# A missing database stops before starting dolt, rather than cloning or pulling from mf.
mv "$T/data/brt/.dolt" "$T/data/brt/.dolt.away"
: > "$EVENTS"
if PATH="$T/bin:$PATH" timeout 5 bash "$T/beads-start" --db brt > "$T/out-missing" 2>&1; then
  echo "FAIL missing database exited 0"; fail=1
else
  echo "ok   missing database exits non-zero"
fi
grep -q 'no database for brt' "$T/out-missing" && echo "ok   missing database says so" || { echo "FAIL missing database output: $(cat "$T/out-missing")"; fail=1; }
if grep -Eq '^git |dolt_(push|pull|commit)|^dolt (clone|fetch|pull|push|remote)( |$)' "$EVENTS"; then
  echo "FAIL missing database touched git/dolt: $(cat "$EVENTS")"; fail=1
else
  echo "ok   missing database made no git or dolt push/pull/clone"
fi
exit "$fail"
