#!/bin/bash
# Tests for mf-health: replays tonight's outages through canned inputs (MF_HEALTH_FAKE) and checks
# what it alerts. Usage: test-mf-health.sh [path to mf-health]
set -u
W=${1:-$(dirname "$0")/mf-health}
T=$(mktemp -d "${TMPDIR:-$HOME/.cache/tmp}/mfh.XXXX"); F=$T/fake; mkdir -p "$F" "$T/home"
printf '#!/bin/sh\necho "$1" >> "%s/sent"\n' "$T" > "$T/send"; chmod +x "$T/send"
fail=0
run() { HOME=$T/home MF_HEALTH_FAKE=$F MF_HEALTH_SEND=$T/send MF_HEALTH_REPOS="microforge wicket" "$W"; }
st=$T/home/.local/state/mf-health
sent() { cat "$T/sent" 2>/dev/null | wc -l; }
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi; }
age() { echo $(( $(date +%s) - $1 * 60 )) > "$2"; }
reset() { rm -rf "$st" "$T/sent"; echo "not draining; 5 run(s) still going" > $F/drain; printf 'a\nb\n' > $F/boxes; echo 0.4 > $F/page; : > $F/queue_microforge; : > $F/queue_wicket; echo 0 > $F/box_errors_microforge; echo 0 > $F/box_errors_wicket; }

# 1. Busy but moving: fewer boxes than runs, but new boxes keep starting.
reset; for i in 1 2 3 4; do printf "a\nb$i\n" > $F/boxes; run; done
check "busy CI whose boxes keep starting stays quiet" "$(sent)" 0
# 2. Idle: nothing going, no boxes.
reset; echo "not draining; 0 run(s) still going" > $F/drain; : > $F/boxes; run; run; run; run
check "idle CI stays quiet" "$(sent)" 0
# 3. One long job, nothing else waiting: 1 run, 1 box, no new start for an hour.
reset; echo "not draining; 1 run(s) still going" > $F/drain; echo a > $F/boxes; run; age 60 $st/last_start; run; run; run
check "one long job with nothing waiting stays quiet" "$(sent)" 0
# 4. Tonight 20:04: one long box running, 16 runs going, no new box for 11 min.
reset; echo "not draining; 16 run(s) still going" > $F/drain; echo a > $F/boxes; run; age 11 $st/last_start; run; run; run
check "a stall behind one long job alerts once" "$(sent)" 1
grep -q 'CI stalled: 16 run(s) going, 1 CI box(es) running' "$T/sent" && echo "ok   the alert says what stalled" || { echo "FAIL alert text: $(cat $T/sent)"; fail=1; }
run; check "and not again while it lasts" "$(sent)" 1
printf 'a\nnew\n' > $F/boxes; run; check "a new box start sends recovered" "$(sent)" 2
# 5. Tonight 21:30: a merge queue batch waits for a CI slot 48 min while branch work runs.
reset; echo "merge queue #7: the batch of 7: its test is waiting for a CI slot" > $F/queue_microforge
for i in 1 2 3 4; do printf "a\nq$i\n" > $F/boxes; run; done; check "a queue batch waiting under 15 min stays quiet" "$(sent)" 0
age 16 $st/queue_wait_microforge; run; run; run
check "a queue batch waiting 15+ min for a slot alerts" "$(sent)" 1
grep -q "microforge's merge queue" "$T/sent" && echo "ok   the alert names the repo" || { echo "FAIL alert text: $(cat $T/sent)"; fail=1; }
# 7. 2026-12-13 18:00-19:36: every job with three recorded means refused at box start, boxes busy.
reset; echo 2 > $F/box_errors_microforge; for i in 1 2 3; do printf "a\nr$i\n" > $F/boxes; run; done
check "two box-start errors stay quiet" "$(sent)" 0
reset; echo 4 > $F/box_errors_microforge; for i in 1 2 3; do printf "a\nr$i\n" > $F/boxes; run; done
check "runs failing at box start alert" "$(sent)" 1
grep -q "errored at box start" "$T/sent" && echo "ok   the alert says so" || { echo "FAIL alert text: $(cat $T/sent)"; fail=1; }
# 6. mf down, and mf slow.
reset; echo "Connection refused" > $F/drain; run; run; run
check "mf not answering alerts" "$(sent)" 1
reset; echo 8.8 > $F/page; for i in 1 2 3; do printf "a\ns$i\n" > $F/boxes; run; done
check "a 9 s API call alerts" "$(sent)" 1
rm -rf "$T"
exit $fail
