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
has() { grep -Fq -- "$2" "$3" && echo "ok   $1" || { echo "FAIL $1: missing [$2] in $3"; fail=1; }; }
hasnot() { ! grep -Fq -- "$2" "$3" && echo "ok   $1" || { echo "FAIL $1: found [$2] in $3"; fail=1; }; }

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
orig="$*"
pass=full
filter=""
while [ $# -gt 0 ]; do
  case "$1" in
    --no-tests=pass) pass=prior ;;
    --no-tests=fail) pass=rerun ;;
    -E) shift; filter=$1 ;;
  esac
  shift
done
echo "$pass${filter:+ $filter}" >> "$FAKE_LOG"
echo "$orig" >> "$FAKE_ARGS"
case "$pass" in
  full) rep=${FAKE_FULL_REPORT:-}; code=${FAKE_FULL_EXIT:-0} ;;
  rerun) rep=${FAKE_RERUN_REPORT:-}; code=${FAKE_RERUN_EXIT:-0} ;;
  *) rep=""; code=${FAKE_EXIT:-0} ;;
esac
if [ -n "$rep" ]; then
  mkdir -p target/nextest/ci
  cp "$rep" target/nextest/ci/junit.xml
  exit "$code"
fi
[ "${FAKE_NO_REPORT:-}" = 1 ] && exit "$code"
mkdir -p target/nextest/ci
case " ${FAKE_FAIL:-} " in
  *" $pass "*) echo "<testsuite name=\"$pass\"><testcase name=\"x\"><failure/></testcase></testsuite>" > target/nextest/ci/junit.xml; exit 100 ;;
esac
echo "<testsuite name=\"$pass\"/>" > target/nextest/ci/junit.xml
exit "$code"
CARGO
chmod +x "$T/bin/cargo"
printf '#!/bin/sh\necho "units $*" >> "$FAKE_ARGS"\n' > "$T/work/deploy/ci-units.sh"

# run NAME [VAR=VALUE...]: runs the step in a fresh $MF_OUT with the given environment; leaves
# its exit status in $T/rc, its runs in $T/log and its output in $T/out.
run() {
  name=$1; shift
  rm -rf "$T/mfout" "$T/target" "$T/work/target" "$T/log"
  : > "$T/log"; : > "$T/args"
  rc=0
  (cd "$T/work" && env -u MF_TEST_PART -u MF_PRIOR_FAILURES -u MF_BISECT -u MF_QUEUE_CANDIDATE -u MF_REF PATH="$T/bin:$PATH" MF_OUT="$T/mfout" CARGO_TARGET_DIR="$T/target" FAKE_LOG="$T/log" FAKE_ARGS="$T/args" "$@" sh deploy/ci-tests.sh) > "$T/out" 2>&1 || rc=$?
  echo "$rc" > "$T/rc"
}
runs() { paste -sd';' "$T/log"; }
report() { cat "$T/mfout/artifacts/$1" 2>/dev/null || echo none; }

printf '%s\n' '{"classname":"mf","name":"ci::tests::a_test","file":"src/ci.rs","line":42}' '{"name":"bare_name"}' '{"classname":"mf::e2e","name":"merge_flow"}' > "$T/prior.jsonl"
P='test(=bare_name) | test(=ci::tests::a_test) | test(=merge_flow)'

run "no variables"
check "no variables: one full run" "$(runs)" "full"
has "no variables: full run always passes --no-fail-fast" "--no-fail-fast" "$T/args"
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
hasnot "prior file: first pass filter has no binary_id" "binary_id" "$T/log"

run "prior file, still failing" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_FAIL=prior
check "prior file, still failing: the suite still runs" "$(runs)" "prior $P;full"
check "prior file, still failing: fails though the suite passed" "$(cat "$T/rc")" 100
check "prior file, still failing: the suite's report" "$(report junit.xml)" '<testsuite name="full"/>'
check "prior file, still failing: the first pass's failures kept" "$(report prior-failures/junit.xml)" '<testsuite name="prior"><testcase name="x"><failure/></testcase></testsuite>'

run "prior file, e2e skipped" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_E2E=skip
check "prior file, e2e skipped: both passes leave them out" "$(runs)" "prior ($P) & not binary(e2e);full not binary(e2e)"

run "prior pass error, full suite passes" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_EXIT=94
check "prior pass error: still runs the full suite" "$(runs)" "prior $P;full"
check "prior pass error: the full suite's pass decides" "$(cat "$T/rc")" 0
check "prior pass error: the full suite's report" "$(report junit.xml)" '<testsuite name="full"/>'
check "prior pass error: no first-pass failure report kept" "$(report prior-failures/junit.xml)" none
has "prior pass error: says the first pass exited 94" 'first pass exited 94' "$T/out"

run "prior pass error, full suite fails" MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_EXIT=94 FAKE_FAIL=full
check "prior pass error, suite failing: still runs the full suite" "$(runs)" "prior $P;full"
check "prior pass error, suite failing: the full suite's failure decides" "$(cat "$T/rc")" 100

run "bisect, prior pass error" MF_PRIOR_FAILURES="$T/prior.jsonl" MF_BISECT=1 FAKE_EXIT=94
check "bisect, prior pass error: still runs the full suite" "$(runs)" "prior $P;full"
check "bisect, prior pass error: the full suite's pass decides" "$(cat "$T/rc")" 0
check "bisect, prior pass error: the full suite's report" "$(report junit.xml)" '<testsuite name="full"/>'
has "bisect, prior pass error: says the first pass exited 94" 'first pass exited 94' "$T/out"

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

# mf-hpwj: candidate flaky rerun fixtures.
cat > "$T/full1.xml" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="2" failures="1" errors="0">
  <testsuite name="probe" tests="2" failures="1" errors="0">
    <testcase name="bad" classname="probe"><failure message="panicked &quot;x&quot;" type="test failure with exit code 101">first &lt;fail&gt; &amp; ]]&gt; "q"
line2</failure></testcase>
    <testcase name="good" classname="probe"/>
  </testsuite>
</testsuites>
XML
cat > "$T/rerun1.xml" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="1" failures="0" errors="0"><testsuite name="probe" tests="1" failures="0" errors="0"><testcase name="bad" classname="probe"/></testsuite></testsuites>
XML
cat > "$T/fail1.xml" <<'XML'
<testsuites name="nextest-run" tests="1" failures="1" errors="0"><testsuite name="probe" tests="1" failures="1" errors="0"><testcase name="bad" classname="probe"><failure>second failure</failure></testcase></testsuite></testsuites>
XML
cat > "$T/full2.xml" <<'XML'
<testsuites name="nextest-run" tests="3" failures="2" errors="0"><testsuite name="probe" tests="3" failures="2" errors="0">
<testcase name="bad" classname="probe"><failure>one</failure></testcase>
<testcase name="worse" classname="probe"><failure>two</failure></testcase>
<testcase name="good" classname="probe"/></testsuite></testsuites>
XML
cat > "$T/rerun2one.xml" <<'XML'
<testsuites name="nextest-run" tests="1" failures="0" errors="0"><testsuite name="probe" tests="1" failures="0" errors="0"><testcase name="bad" classname="probe"/></testsuite></testsuites>
XML
cat > "$T/full4.xml" <<'XML'
<testsuites name="nextest-run" tests="4" failures="4" errors="0"><testsuite name="probe" tests="4" failures="4" errors="0">
<testcase name="a" classname="probe"><failure>a</failure></testcase>
<testcase name="b" classname="probe"><failure>b</failure></testcase>
<testcase name="c" classname="probe"><failure>c</failure></testcase>
<testcase name="d" classname="probe"><failure>d</failure></testcase></testsuite></testsuites>
XML
cat > "$T/timeout.xml" <<'XML'
<testsuites name="nextest-run" tests="1" failures="1" errors="0"><testsuite name="probe" tests="1" failures="1" errors="0"><testcase name="slow" classname="probe"><failure type="test timeout"/></testcase></testsuite></testsuites>
XML
cat > "$T/mismatch.xml" <<'XML'
<testsuites name="nextest-run" tests="2" failures="2" errors="0"><testsuite name="probe" tests="2" failures="2" errors="0"><testcase name="bad" classname="probe"><failure>one</failure></testcase></testsuite></testsuites>
XML
printf '<testsuites' > "$T/bad.xml"
mkdir -p "$T/nopy"
cat > "$T/nopy/python3" <<'NOPY'
#!/bin/sh
exit 127
NOPY
chmod +x "$T/nopy/python3"
FULL1='MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT='"$T"'/full1.xml FAKE_FULL_EXIT=100'

# shellcheck disable=SC2086
run "candidate: one fails then passes" $FULL1 FAKE_RERUN_REPORT="$T/rerun1.xml"
check "candidate pass: reran just the failed test" "$(runs)" "full;rerun (binary_id(=probe) & test(=bad))"
check "candidate pass: full and rerun both pass --no-fail-fast" "$(grep -c -- '--no-fail-fast' "$T/args")" 2
check "candidate pass: job passes" "$(cat "$T/rc")" 0
has "candidate pass: report has flakyFailure" '<flakyFailure' "$T/mfout/artifacts/junit.xml"
hasnot "candidate pass: no failure left" '<failure' "$T/mfout/artifacts/junit.xml"
has "candidate pass: root failures 0" 'failures="0"' "$T/mfout/artifacts/junit.xml"
has "candidate pass: test count kept" 'tests="2"' "$T/mfout/artifacts/junit.xml"
has "candidate pass: log names ran again" 'running exactly those once more: probe::bad' "$T/out"
has "candidate pass: log says it passed" 'reran 1 test(s) once: all passed' "$T/out"

run "candidate: fails again" $FULL1 FAKE_RERUN_REPORT="$T/fail1.xml" FAKE_RERUN_EXIT=100
check "fails again: reran the same test" "$(runs)" "full;rerun (binary_id(=probe) & test(=bad))"
check "fails again: job fails" "$(cat "$T/rc")" 100
has "fails again: original failure report kept" 'first &lt;fail&gt;' "$T/mfout/artifacts/junit.xml"
hasnot "fails again: no flaky rewrite" '<flakyFailure' "$T/mfout/artifacts/junit.xml"
has "fails again: log says it failed" 'did not all pass or verify (exit 100)' "$T/out"

run "candidate: four failures" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/full4.xml" FAKE_FULL_EXIT=100
check "four failures: no rerun" "$(runs)" "full"
check "four failures: fails" "$(cat "$T/rc")" 100
has "four failures: says more than 3" '4 failed tests (more than 3)' "$T/out"

run "candidate: bisect retest" $FULL1 MF_BISECT=1
check "bisect: no rerun" "$(runs)" "full"
check "bisect: fails" "$(cat "$T/rc")" 100

run "not a candidate" MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/full1.xml" FAKE_FULL_EXIT=100
check "not candidate: no rerun" "$(runs)" "full"
check "not candidate: fails" "$(cat "$T/rc")" 100

run "candidate: main ref" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/main FAKE_FULL_REPORT="$T/full1.xml" FAKE_FULL_EXIT=100
check "main ref: no rerun" "$(runs)" "full"

run "candidate: unreadable report" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/bad.xml" FAKE_FULL_EXIT=100
check "unreadable report: no rerun" "$(runs)" "full"
check "unreadable report: fails" "$(cat "$T/rc")" 100

run "candidate: report short of root failures" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/mismatch.xml" FAKE_FULL_EXIT=100
check "short report: no rerun" "$(runs)" "full"
check "short report: fails" "$(cat "$T/rc")" 100

run "candidate: timeout failure" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/timeout.xml" FAKE_FULL_EXIT=100
check "timeout: no rerun" "$(runs)" "full"
check "timeout: fails" "$(cat "$T/rc")" 100
has "timeout: says why" 'a failed test timed out' "$T/out"

run "candidate: no python3" $FULL1 PATH="$T/nopy:$T/bin:$PATH"
check "no python3: no rerun" "$(runs)" "full"
check "no python3: fails" "$(cat "$T/rc")" 100
has "no python3: says so" 'no usable python3' "$T/out"

run "candidate: rerun report names fewer" MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/full2.xml" FAKE_FULL_EXIT=100 FAKE_RERUN_REPORT="$T/rerun2one.xml"
check "fewer rerun names: tried both" "$(runs)" "full;rerun (binary_id(=probe) & test(=bad)) | (binary_id(=probe) & test(=worse))"
check "fewer rerun names: fails" "$(cat "$T/rc")" 100
has "fewer rerun names: original report kept" '<failure>one</failure>' "$T/mfout/artifacts/junit.xml"
has "fewer rerun names: says why" 'does not name exactly the failed tests' "$T/out"

run "candidate: prior first pass failed" $FULL1 MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_FAIL=prior
check "prior failed: no rerun" "$(runs)" "prior $P;full"
check "prior failed: job fails" "$(cat "$T/rc")" 100

# MF_TEST_PART: only the full suite is split.
run "part" MF_TEST_PART=2/2
check "part: one full run" "$(runs)" "full"
has "part: the full run takes its part" '--partition hash:2/2' "$T/args"
run "part, prior file" MF_TEST_PART=1/2 MF_PRIOR_FAILURES="$T/prior.jsonl" FAKE_E2E=skip
check "part, prior file: a split suite always runs the e2e tests" "$(runs)" "prior $P;full"
check "part, prior file: only the suite is split" "$(grep -c -- '--partition hash:1/2' "$T/args")" 1
sed -n 1p "$T/args" > "$T/first"
hasnot "part, prior file: the first pass is whole" "--partition" "$T/first"
# The candidate rerun's 3 tests are the whole suite's: a part of 2 reruns 1, of 4 none.
# shellcheck disable=SC2086
run "part candidate, one failure" $FULL1 MF_TEST_PART=1/2 FAKE_RERUN_REPORT="$T/rerun1.xml"
check "part candidate, one failure: reruns it" "$(runs)" "full;rerun (binary_id(=probe) & test(=bad))"
check "part candidate, one failure: passes" "$(cat "$T/rc")" 0
run "part candidate, two failures" MF_TEST_PART=2/2 MF_QUEUE_CANDIDATE=1 MF_REF=refs/heads/agent/x FAKE_FULL_REPORT="$T/full2.xml" FAKE_FULL_EXIT=100
check "part candidate, two failures: no rerun" "$(runs)" "full"
check "part candidate, two failures: fails" "$(cat "$T/rc")" 100
has "part candidate, two failures: says why" '2 failed tests (more than 1)' "$T/out"
# shellcheck disable=SC2086
run "four parts candidate" $FULL1 MF_TEST_PART=1/4
check "four parts: no rerun" "$(runs)" "full"
check "four parts: fails" "$(cat "$T/rc")" 100

run "bad part" MF_TEST_PART=half
check "bad part: nothing runs" "$(runs)" ""
check "bad part: fails" "$(cat "$T/rc")" 2

run "part units" MF_TEST_PART=1/2
has "part 1: lists clippy, build and tests (no argument)" 'units ' "$T/args"
check "part 1: no narrower list" "$(grep '^units' "$T/args")" "units "
run "part units" MF_TEST_PART=2/2
check "part 2: lists the test build only" "$(grep '^units' "$T/args")" "units test --no-run"

# The parts ci.yml names, through the real nextest on a small crate: together they run every test
# exactly once, the end-to-end ones included whatever deploy/e2e-needed.sh says, and a test keeps
# its part when others are added (the job that saw it fail runs it again).
parts=$(grep -o 'MF_TEST_PART: "[0-9]/[0-9]"' "$here/../.mf/workflows/ci.yml" | cut -d'"' -f2 | sort)
n=$(printf '%s\n' "$parts" | wc -l)
check "ci.yml: every part once" "$(printf '%s ' $parts)" "$(for k in $(seq "$n"); do printf '%s/%s ' "$k" "$n"; done)"
if cargo nextest --version >/dev/null 2>&1; then
  C="$T/crate"
  mkdir -p "$C/src" "$C/tests" "$C/deploy" "$C/.config"
  cp "$here/ci-tests.sh" "$C/deploy/"
  cp "$T/work/deploy/e2e-needed.sh" "$C/deploy/"
  printf '[package]\nname = "probe"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n' > "$C/Cargo.toml"
  printf 'version = 4\n\n[[package]]\nname = "probe"\nversion = "0.0.0"\n' > "$C/Cargo.lock"
  printf '[profile.ci.junit]\npath = "junit.xml"\n' > "$C/.config/nextest.toml"
  : > "$T/unit"; : > "$T/e2e"
  for i in $(seq 24); do
    printf '#[test]\nfn unit_%s() {}\n' "$i" >> "$C/src/lib.rs"; echo "unit_$i" >> "$T/unit"
  done
  for i in $(seq 8); do
    printf '#[test]\nfn e2e_%s() {}\n' "$i" >> "$C/tests/e2e.rs"; echo "e2e_$i" >> "$T/e2e"
  done
  # crate_part PART: that part of the crate's suite; its tests' names to $T/part, its exit to $rc.
  crate_part() {
    rm -rf "$T/mfout"
    rc=0
    (cd "$C" && env -u MF_PRIOR_FAILURES -u MF_BISECT -u MF_QUEUE_CANDIDATE -u MF_REF -u MF_BOX CARGO_TARGET_DIR="$T/cratetarget" MF_OUT="$T/mfout" MF_TEST_PART="$1" FAKE_E2E=skip sh deploy/ci-tests.sh) > "$T/out" 2>&1 || rc=$?
    grep -o '<testcase name="[^"]*"' "$T/mfout/artifacts/junit.xml" | cut -d'"' -f2 | sort > "$T/part"
  }
  : > "$T/ran"
  for p in $parts; do
    crate_part "$p"
    check "real nextest, part $p: passes" "$rc" 0
    cp "$T/part" "$T/before.${p%/*}"
    cat "$T/part" >> "$T/ran"
  done
  check "real nextest: every test exactly once" "$(sort "$T/ran" | paste -sd' ')" "$(cat "$T/unit" "$T/e2e" | sort | paste -sd' ')"

  # mf-g5g0: a hint naming a binary this build lacks must not make nextest refuse the first-pass
  # filterset (exit 94). The filter selects by test name, so the named test runs and the full suite
  # decides, with and without MF_BISECT=1.
  printf '%s\n' '{"classname":"no-such-binary","name":"unit_1"}' > "$T/missing-binary.jsonl"
  for bisect in "" 1; do
    rm -rf "$T/mfout"
    rc=0
    if [ -n "$bisect" ]; then
      (cd "$C" && env -u MF_TEST_PART -u MF_QUEUE_CANDIDATE -u MF_REF -u MF_BOX CARGO_TARGET_DIR="$T/cratetarget" MF_OUT="$T/mfout" MF_PRIOR_FAILURES="$T/missing-binary.jsonl" MF_BISECT=1 FAKE_E2E=run sh deploy/ci-tests.sh) > "$T/out" 2>&1 || rc=$?
    else
      (cd "$C" && env -u MF_TEST_PART -u MF_BISECT -u MF_QUEUE_CANDIDATE -u MF_REF -u MF_BOX CARGO_TARGET_DIR="$T/cratetarget" MF_OUT="$T/mfout" MF_PRIOR_FAILURES="$T/missing-binary.jsonl" FAKE_E2E=run sh deploy/ci-tests.sh) > "$T/out" 2>&1 || rc=$?
    fi
    check "real nextest, missing binary hint${bisect:+, bisect}: passes" "$rc" 0
    has "real nextest, missing binary hint${bisect:+, bisect}: first pass ran by test name" 'first pass: the tests this job failed before: test(=unit_1)' "$T/out"
    has "real nextest, missing binary hint${bisect:+, bisect}: ran the full suite" 'ci-tests: full suite' "$T/out"
  done

  # More tests; one fails, printing what looks like nextest's own PASS line. A status file left
  # over from an earlier run changes nothing.
  printf '#[test]\nfn added_%s() {}\n' 1 2 3 4 5 >> "$C/src/lib.rs"
  printf '#[test]\nfn broken() { eprintln!("    PASS [a line of my own]"); panic!() }\n' >> "$C/src/lib.rs"
  printf '[profile.ci]\nfailure-output = "immediate-final"\n[profile.ci.junit]\npath = "junit.xml"\n' > "$C/.config/nextest.toml"
  failed=0
  for p in $parts; do
    mkdir -p "$T/mfout/artifacts"
    crate_part "$p"
    check "real nextest, more tests, part $p: keeps its tests" "$(comm -23 "$T/before.${p%/*}" "$T/part" | paste -sd' ')" ""
    if grep -qx broken "$T/part"; then
      failed=$((failed + 1))
      check "real nextest: the failing part fails" "$rc" 100
      check "real nextest: the test's own PASS line is kept, both times" "$(grep -c 'PASS \[a line of my own\]' "$T/out")" 2
    else
      check "real nextest: the other part passes" "$rc" 0
    fi
  done
  check "real nextest: one part had the failing test" "$failed" 1
else
  echo "skip: no cargo nextest here to check the parts with"
fi

# Progress: a sleep that is over at once, so the minute passes, and a nextest that runs three
# tests through the runner it was given: two end, one is still going when the line is printed.
mkdir -p "$T/fast"
cat > "$T/fast/sleep" <<'SLEEP'
#!/bin/sh
PATH=/usr/bin:/bin exec sleep 0.1
SLEEP
cat > "$T/fast/cargo" <<'CARGO'
#!/bin/sh
while [ "$1" != --config ]; do shift; done
runner=$(printf '%s' "$2" | sed "s/.*runner=\['sh','\([^']*\)','\([^']*\)'\]/\1 \2/")
set -- $runner
sh "$1" "$2" true --list
sh "$1" "$2" true --exact t1
sh "$1" "$2" true --exact t2
sh "$1" "$2" sh -c 'PATH=/usr/bin:/bin; sleep 1' --exact t3
printf 'as it was, no newline'
exit 100
CARGO
chmod +x "$T/fast/sleep" "$T/fast/cargo"
run "progress" PATH="$T/fast:$PATH"
check "progress: cargo's exit status is the step's" "$(cat "$T/rc")" 100
has "progress: tests done, not those still running" 'ci-tests: progress: 2 tests done' "$T/out"
hasnot "progress: the running one is not done" 'progress: 3 tests' "$T/out"
has "progress: cargo's output as it was" 'as it was, no newline' "$T/out"
# Nothing kept in a file or a pipe can stand in for cargo's status (the review's two cases): not a
# read-only success left where the status once went, and not progress that fails.
cat > "$T/fast/cargo" <<'CARGO'
#!/bin/sh
echo 0 > "$MF_OUT/artifacts/.nextest-exit"
chmod 400 "$MF_OUT/artifacts/.nextest-exit"
exit 100
CARGO
run "stale status" PATH="$T/fast:$PATH"
check "a stale success: the step still fails" "$(cat "$T/rc")" 100
printf '#!/bin/sh\nexit 13\n' > "$T/fast/sleep"
run "progress fails" PATH="$T/fast:$PATH"
check "progress failing: the step still fails" "$(cat "$T/rc")" 100
printf '#!/bin/sh\nexit 1\n' > "$T/fast/mktemp"
chmod +x "$T/fast/mktemp"
printf '#!/bin/sh\nexit 100\n' > "$T/fast/cargo"
run "progress, no scratch" PATH="$T/fast:$PATH"
check "no scratch directory: the tests still run, their status kept" "$(cat "$T/rc")" 100

[ "$fail" = 0 ] || { echo "--- last output ---"; cat "$T/out"; }
exit "$fail"
