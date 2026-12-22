#!/bin/sh
# Tests deploy/ci-tests.sh (mf-l2is), CI's tests step, with a fake cargo that logs each nextest run
# and fails the ones the case asks it to: no variables run the suite once; a prior-failures file
# runs its tests first, then the suite; MF_BISECT=1 stops after a first pass that failed and runs
# the suite after one that passed; a missing or garbled file runs the suite; the e2e skip applies
# to both passes; the job fails whenever either pass failed. The script's shell and jq run as
# shipped; deploy/e2e-needed.sh is a stub saying run or skip.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected [$3], got [$2]"; fail=1; fi; }

mkdir -p "$T/bin" "$T/work/deploy"
cp "$here/ci-tests.sh" "$T/work/deploy/ci-tests.sh"
cat > "$T/work/deploy/e2e-needed.sh" <<'E2E'
#!/bin/sh
[ "${FAKE_E2E:-run}" = run ]
E2E
# Logs `prior <filter>` or `full[ <filter>]` per run; FAKE_FAIL lists the passes that fail. Writes
# a JUnit report naming the pass where nextest's ci profile does: the workspace's target/nextest/ci,
# not $CARGO_TARGET_DIR (which a CI job box points at its warm target). FAKE_NO_REPORT=1 writes none.
cat > "$T/bin/cargo" <<'CARGO'
#!/bin/sh
pass=full
filter=""
while [ $# -gt 0 ]; do
  case "$1" in
    --no-tests=pass) pass=prior ;;
    -E) shift; filter=$1 ;;
  esac
  shift
done
echo "$pass${filter:+ $filter}" >> "$FAKE_LOG"
[ "${FAKE_NO_REPORT:-}" = 1 ] && exit 0
mkdir -p target/nextest/ci
case " ${FAKE_FAIL:-} " in
  *" $pass "*) echo "<testsuite name=\"$pass\"><testcase name=\"x\"><failure/></testcase></testsuite>" > target/nextest/ci/junit.xml; exit 100 ;;
esac
echo "<testsuite name=\"$pass\"/>" > target/nextest/ci/junit.xml
CARGO
chmod +x "$T/bin/cargo"

# run NAME [VAR=VALUE...]: runs the step in a fresh $MF_OUT with the given environment; leaves
# its exit status in $T/rc, its runs in $T/log and its output in $T/out.
run() {
  name=$1; shift
  rm -rf "$T/mfout" "$T/target" "$T/work/target" "$T/log"
  : > "$T/log"
  rc=0
  (cd "$T/work" && env -u MF_PRIOR_FAILURES -u MF_BISECT PATH="$T/bin:$PATH" MF_OUT="$T/mfout" CARGO_TARGET_DIR="$T/target" FAKE_LOG="$T/log" "$@" sh deploy/ci-tests.sh) > "$T/out" 2>&1 || rc=$?
  echo "$rc" > "$T/rc"
}
runs() { paste -sd';' "$T/log"; }
report() { cat "$T/mfout/artifacts/$1" 2>/dev/null || echo none; }

printf '%s\n' '{"classname":"mf","name":"ci::tests::a_test","file":"src/ci.rs","line":42}' '{"name":"bare_name"}' '{"classname":"mf::e2e","name":"merge_flow"}' > "$T/prior.jsonl"
P='(binary_id(=mf) & test(=ci::tests::a_test)) | (binary_id(=mf::e2e) & test(=merge_flow)) | test(=bare_name)'

run "no variables"
check "no variables: one full run" "$(runs)" "full"
check "no variables: passes" "$(cat "$T/rc")" 0
check "no variables: its report" "$(report junit.xml)" '<testsuite name="full"/>'

run "no variables, failing" FAKE_FAIL=full
check "no variables, failing: one full run" "$(runs)" "full"
check "no variables, failing: fails" "$(cat "$T/rc")" 100

run "e2e skipped" FAKE_E2E=skip
check "e2e skipped: one full run without them" "$(runs)" "full not binary(e2e)"

run "prior file" MF_PRIOR_FAILURES="$T/prior.jsonl"
check "prior file: named tests first, then the suite" "$(runs)" "prior $P;full"
check "prior file: passes" "$(cat "$T/rc")" 0
check "prior file: the suite's report" "$(report junit.xml)" '<testsuite name="full"/>'
check "prior file: no first-pass report when it passed" "$(report prior-failures/junit.xml)" none

run "prior file, still failing" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_FAIL=prior
check "prior file, still failing: the suite still runs" "$(runs)" "prior $P;full"
check "prior file, still failing: fails though the suite passed" "$(cat "$T/rc")" 100
check "prior file, still failing: the suite's report" "$(report junit.xml)" '<testsuite name="full"/>'
check "prior file, still failing: the first pass's failures kept" "$(report prior-failures/junit.xml)" '<testsuite name="prior"><testcase name="x"><failure/></testcase></testsuite>'

run "prior file, e2e skipped" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_E2E=skip
check "prior file, e2e skipped: both passes leave them out" "$(runs)" "prior ($P) & not binary(e2e);full not binary(e2e)"

run "bisect, still failing" MF_PRIOR_FAILURES="$T/prior.jsonl" MF_BISECT=1 FAKE_FAIL=prior
check "bisect, still failing: stops after the first pass" "$(runs)" "prior $P"
check "bisect, still failing: fails" "$(cat "$T/rc")" 100
check "bisect, still failing: the first pass's report" "$(report junit.xml)" '<testsuite name="prior"><testcase name="x"><failure/></testcase></testsuite>'
grep -q 'stopping before the full suite' "$T/out" && echo "ok   bisect, still failing: says it stopped" || { echo "FAIL bisect: no stop line"; cat "$T/out"; fail=1; }

run "bisect, all passing" MF_PRIOR_FAILURES="$T/prior.jsonl" MF_BISECT=1
check "bisect, all passing: the full suite" "$(runs)" "prior $P;full"
check "bisect, all passing: passes" "$(cat "$T/rc")" 0

run "bisect, all passing, suite failing" MF_PRIOR_FAILURES="$T/prior.jsonl" MF_BISECT=1 FAKE_FAIL=full
check "bisect, suite failing: fails" "$(cat "$T/rc")" 100

run "bisect, no file" MF_BISECT=1
check "bisect, no file: one full run" "$(runs)" "full"

run "missing file" MF_PRIOR_FAILURES="$T/nope.jsonl" MF_BISECT=1
check "missing file: one full run" "$(runs)" "full"
grep -q 'not readable' "$T/out" && echo "ok   missing file: says so" || { echo "FAIL missing file: no message"; fail=1; }

printf '%s\n' 'not json' '{"name":' '[1,2]' '{"name":"has space"}' '{"name":"x) | all()"}' '{"name":7}' > "$T/garbled.jsonl"
run "garbled file" MF_PRIOR_FAILURES="$T/garbled.jsonl" MF_BISECT=1
check "garbled file: one full run" "$(runs)" "full"
grep -q 'names no test' "$T/out" && echo "ok   garbled file: says so" || { echo "FAIL garbled file: no message"; fail=1; }

printf '%s\n' 'garbage' '{"classname":"mf; rm","name":"ok::named"}' '{"name":"(bad)"}' > "$T/mixed.jsonl"
run "partly garbled file" MF_PRIOR_FAILURES="$T/mixed.jsonl"
check "partly garbled file: its usable names first" "$(runs)" "prior test(=ok::named);full"

run "no report" FAKE_NO_REPORT=1
check "no report: still one full run" "$(runs)" "full"
grep -q 'no JUnit report at target/nextest/ci/junit.xml' "$T/out" && echo "ok   no report: says so" || { echo "FAIL no report: not logged"; fail=1; }

[ "$fail" = 0 ] || { echo "--- last output ---"; cat "$T/out"; }
exit "$fail"
