#!/bin/sh
# microforge's CI tests step (mf-l2is): the tests a job failed before first, then the suite.
#
# mf may hand the job MF_PRIOR_FAILURES, a JSON Lines file naming tests it failed before, and
# MF_BISECT=1 on a merge queue bisect retest (docs/manual.md, "Prior failures", mf-zgot). Then:
#   1. every named test runs first by test name only (a name in two binaries runs both), all of
#      them, reporting each failure (no fail-fast); a name the suite no longer has is skipped;
#   2. on a bisect retest, if any of them still failed (nextest exit 100), the job stops there,
#      failing; any other nonzero exit from the first pass (a filter nextest refuses, say) is
#      logged, and the full suite runs and decides, on a bisect retest too;
#   3. otherwise the full suite runs as it always did.
# With neither variable, or a file with no usable line, only step 3 runs. The end-to-end tests are
# left out of both passes when deploy/e2e-needed.sh says the branch can't affect them (mf-8sr.2).
#
# MF_TEST_PART=K/N (mf-0ofa; ci.yml sets it as the job's env) makes step 3 run only part K of N of
# the suite, so N jobs share it; the other passes run exactly the tests they name. A split suite
# always includes the end-to-end tests. About once a minute a "ci-tests: progress" line says how
# many tests are done.
#
# Reports: the last pass's JUnit report is $MF_OUT/artifacts/junit.xml; a first pass whose tests
# failed (exit 100) and was followed by the full suite also leaves its own report under
# $MF_OUT/artifacts/prior-failures/, so mf (which reads every junit.xml under $MF_OUT) sees every
# failure. A first pass's test failure fails the job even if the full suite passes; any other
# nonzero exit from the first pass is an error rather than a test failure (logged), and the full
# suite's result alone decides. Stopping early never turns a failure into a pass.
#
# Merge queue candidate only (mf sets MF_QUEUE_CANDIDATE=1; never main, a branch, or a profile's
# env): when the full suite fails in at most 3 tests, none timed out, and the report names every
# failure its root counts, those tests run once more here (retries 0). All passing and the rerun
# report naming exactly them: the full report is rewritten with them passed plus <flakyFailure>
# (mf reads "pass with warnings" and counts them), and the job passes. Any error or missing
# python3 leaves the original report and failure as today.
set -u
# nextest keeps its reports under the workspace's own target/nextest/ (its store), whatever
# CARGO_TARGET_DIR says: a CI job box sets that to its warm target, which has none of them.
report=target/nextest/ci/junit.xml
out="${MF_OUT:?MF_OUT is not set}/artifacts"
mkdir -p "$out"

part=""
case "${MF_TEST_PART:-}" in
  "") ;;
  [1-9]/[1-9]) part=$MF_TEST_PART ;;
  *)
    echo "ci-tests: MF_TEST_PART=$MF_TEST_PART is not K/N"
    exit 2
    ;;
esac

# The parts of a split suite run in different boxes, and one without main's commit (GitHub's) can't
# tell what a branch changed: every part runs the end-to-end tests, or they would run by halves.
if [ -n "$part" ]; then
  echo "end-to-end tests run: a split suite always runs them"
  scope=""
elif sh deploy/e2e-needed.sh; then
  scope=""
else
  scope="not binary(e2e)"
fi

# keep DEST: the last run's JUnit report to DEST, saying so if there is none, so a missing report
# is seen in the log instead of leaving mf nothing to read.
keep() {
  mkdir -p "$(dirname "$1")"
  if [ -f "$report" ]; then
    cp "$report" "$1"
  else
    echo "ci-tests: no JUnit report at $report to keep as $1"
  fi
}

# tick PIDS: about once a minute, how many tests are done: those started (a line in PIDS each, the
# test's pid) less those still running.
tick() {
  trap '[ -z "${!:-}" ] || kill "$!" 2>/dev/null; exit 0' TERM
  while :; do
    sleep 60 &
    wait $! || exit 0
    [ -s "$1" ] || continue
    finished=0
    while read -r pid; do
      kill -0 "$pid" 2>/dev/null || finished=$((finished + 1))
    done < "$1"
    echo "ci-tests: progress: $finished tests done"
  done
}

# nextest [ARG...]: one run of the ci profile, its JUnit report fresh. Its output and exit status
# are cargo's own. Progress comes from beside it: a target runner, which nextest starts each test
# through, notes the test's pid (exec keeps it) for tick. Without a scratch directory, no progress.
nextest() {
  rm -f "$report"
  ticker=""
  if scratch=$(mktemp -d); then
    cat > "$scratch/run" <<'RUN'
#!/bin/sh
# run PIDS PROGRAM [ARG...]: nextest runs one test as `PROGRAM --exact NAME ...`; lists aren't one.
pids=$1
shift
case " $* " in *" --exact "*) echo $$ >> "$pids" ;; esac
exec "$@"
RUN
    : > "$scratch/pids"
    set -- --config "target.'cfg(all())'.runner=['sh','$scratch/run','$scratch/pids']" "$@"
    tick "$scratch/pids" &
    ticker=$!
  fi
  # --no-fail-fast whatever the branch's .config/nextest.toml profile says, so it can't hide a failure from the rerun.
  code=0
  cargo nextest run --offline --locked --no-fail-fast --profile ci --cargo-quiet "$@" || code=$?
  if [ -n "$ticker" ]; then
    kill "$ticker" 2>/dev/null
    wait "$ticker" 2>/dev/null
    rm -rf "$scratch"
  fi
  return "$code"
}

# One filterset term per usable line: an object whose name is made of characters a Rust test path
# has. The filter selects by test name only: a classname naming a binary the build lacks (a branch
# renamed or removed it) would make nextest refuse the whole filterset. Anything else is skipped,
# so a garbled line or file can't break the filter, only leave it shorter.
prior=""
if [ -n "${MF_PRIOR_FAILURES:-}" ] && ! command -v jq >/dev/null 2>&1; then
  echo "ci-tests: no jq to read MF_PRIOR_FAILURES with; running the full suite"
elif [ -n "${MF_PRIOR_FAILURES:-}" ] && [ -r "$MF_PRIOR_FAILURES" ]; then
  prior=$(jq -R -r '
    fromjson? | select(type == "object")
    | select((.name | type) == "string" and (.name | test("^[A-Za-z0-9_:]+$")))
    | "test(=\(.name))"' "$MF_PRIOR_FAILURES" 2>/dev/null | LC_ALL=C sort -u | paste -sd'|' - | sed 's/|/ | /g')
  [ -n "$prior" ] || echo "ci-tests: MF_PRIOR_FAILURES names no test this step can run; running the full suite"
elif [ -n "${MF_PRIOR_FAILURES:-}" ]; then
  echo "ci-tests: MF_PRIOR_FAILURES ($MF_PRIOR_FAILURES) is not readable; running the full suite"
fi

status=0
if [ -n "$prior" ]; then
  filter="$prior"
  [ -z "$scope" ] || filter="($prior) & $scope"
  echo "ci-tests: first pass: the tests this job failed before: $filter"
  first=0
  nextest --no-tests=pass -E "$filter" || first=$?
  if [ "$first" -eq 100 ]; then
    status=$first
    if [ "${MF_BISECT:-}" = 1 ]; then
      echo "ci-tests: bisect retest: a test that failed before still fails; stopping before the full suite"
      keep "$out/junit.xml"
      exit "$status"
    fi
    keep "$out/prior-failures/junit.xml"
    echo "ci-tests: first pass failed (exit 100); running the full suite to the end"
  elif [ "$first" -ne 0 ]; then
    echo "ci-tests: first pass exited $first (not 100, tests failed): not a test failure; running the full suite, whose result decides"
  else
    echo "ci-tests: first pass: every test that failed before passed; running the full suite"
  fi
fi

echo "ci-tests: full suite${part:+, part $part}${scope:+ ($scope)}"
full=0
set --
# hash, not count: a test stays in its part when others come and go, so the job that saw it fail
# (mf hands each job its own prior failures) is the job that runs it.
[ -z "$part" ] || set -- --partition "hash:$part"
[ -z "$scope" ] || set -- "$@" -E "$scope"
nextest "$@" || full=$?
keep "$out/junit.xml"
# Only the first part's job runs clippy and the build (ci.yml): another part lists what it built.
case "$part" in
  "" | 1/*) sh deploy/ci-units.sh || true ;;
  *) sh deploy/ci-units.sh 'test --no-run' || true ;;
esac

# On a merge queue candidate only (mf sets MF_QUEUE_CANDIDATE=1 for a real candidate; absent or
# unknown means none), when the full suite failed in at most 3 timed-out-free tests and its report
# is whole, run exactly those tests once more in this box. All passing: rewrite the full report
# with each as passed plus a <flakyFailure> carrying the first failure's text (mf reads that as
# "pass with warnings" and counts it). Any problem leaves the original report and failure as today.
rerun_few_failures() {
  [ "${MF_QUEUE_CANDIDATE:-}" = 1 ] || return 0
  [ "${MF_BISECT:-}" != 1 ] || return 0
  [ -n "${MF_REF:-}" ] && [ "${MF_REF:-}" != refs/heads/main ] || return 0
  [ "$status" -eq 0 ] && [ "$full" -eq 100 ] || return 0
  # At most 3 failed tests in the whole suite: a part of N gets 3/N of them, rounded down.
  most=3
  [ -z "$part" ] || most=$((3 / ${part#*/}))
  [ "$most" -gt 0 ] || return 0
  if ! command -v python3 >/dev/null 2>&1 || ! python3 -c 'import xml.etree.ElementTree' >/dev/null 2>&1; then
    echo "ci-tests: no usable python3 for a flaky rerun; job fails as today"
    return 0
  fi
  if ! pre=$(python3 - "$out/junit.xml" "$most" <<'PY'
import re, sys, xml.etree.ElementTree as ET
def tag(e): return e.tag.rsplit("}", 1)[-1]
def num(e, k):
    v = e.attrib.get(k)
    if v is None or not re.fullmatch(r"[0-9]+", v): raise ValueError("root has no numeric " + k)
    return int(v)
def failed(tc):
    return [c for c in list(tc) if tag(c) in ("failure", "error")]
try:
    root = ET.parse(sys.argv[1]).getroot()
    total = num(root, "failures") + num(root, "errors")
    items = []
    for tc in (e for e in root.iter() if tag(e) == "testcase"):
        fs = failed(tc)
        if not fs: continue
        if any("timeout" in f.attrib.get("type", "").lower() for f in fs): raise ValueError("a failed test timed out")
        cn, name = tc.attrib.get("classname", ""), tc.attrib.get("name", "")
        if not re.fullmatch(r"[A-Za-z0-9_:/-]+", cn) or not re.fullmatch(r"[A-Za-z0-9_:]+", name): raise ValueError("a failed test is not safely named")
        items.append((cn, name))
    if not items: raise ValueError("report names no failed testcase")
    if total != len(items): raise ValueError(f"report names {len(items)} failed test(s), root says {total} failures/errors")
    most = int(sys.argv[2])
    if len(items) > most: raise ValueError(f"{len(items)} failed tests (more than {most})")
    if len(set(items)) != len(items): raise ValueError("duplicate failed test")
    print(" | ".join(f"(binary_id(={cn}) & test(={name}))" for cn, name in items))
    print(", ".join(f"{cn}::{name}" for cn, name in items))
    print(len(items))
except Exception as e:
    print("ci-tests: full report is not rerunnable: " + str(e), file=sys.stderr)
    sys.exit(1)
PY
  ); then
    echo "ci-tests: not rerunning failed tests; job fails as today"
    return 0
  fi
  filter=$(printf '%s\n' "$pre" | sed -n '1p')
  names=$(printf '%s\n' "$pre" | sed -n '2p')
  count=$(printf '%s\n' "$pre" | sed -n '3p')
  echo "ci-tests: full suite failed in $count test(s); running exactly those once more: $names"
  rerun=0
  nextest --retries 0 --no-tests=fail -E "$filter" || rerun=$?
  if [ "$rerun" -eq 0 ] && python3 - "$out/junit.xml" "$report" <<'PY'
import os, re, sys, tempfile, xml.etree.ElementTree as ET
def tag(e): return e.tag.rsplit("}", 1)[-1]
def num(e, k):
    v = e.attrib.get(k)
    if v is None or not re.fullmatch(r"[0-9]+", v): raise ValueError("root has no numeric " + k)
    return int(v)
def failed(tc):
    return [c for c in list(tc) if tag(c) in ("failure", "error")]
def safe(cn, name):
    return re.fullmatch(r"[A-Za-z0-9_:/-]+", cn) and re.fullmatch(r"[A-Za-z0-9_:]+", name)
try:
    full_path, rerun_path = sys.argv[1], sys.argv[2]
    ft = ET.parse(full_path); froot = ft.getroot()
    total = num(froot, "failures") + num(froot, "errors")
    orig = []
    for tc in (e for e in froot.iter() if tag(e) == "testcase"):
        fs = failed(tc)
        if not fs: continue
        if any("timeout" in f.attrib.get("type", "").lower() for f in fs): raise ValueError("a failed test timed out")
        cn, name = tc.attrib.get("classname", ""), tc.attrib.get("name", "")
        if not safe(cn, name): raise ValueError("a failed test is not safely named")
        orig.append((cn, name, tc, fs))
    expected = [(cn, name) for cn, name, _, _ in orig]
    if total != len(orig) or not 1 <= len(orig) <= 3 or len(set(expected)) != len(expected): raise ValueError("full report changed")
    rr = ET.parse(rerun_path); rroot = rr.getroot()
    if num(rroot, "failures") + num(rroot, "errors") != 0: raise ValueError("rerun report has failures or errors")
    got = []
    for tc in (e for e in rroot.iter() if tag(e) == "testcase"):
        if failed(tc) or any(tag(c) in ("skipped", "flakyFailure") for c in list(tc)): raise ValueError("rerun report is not all passed")
        cn, name = tc.attrib.get("classname", ""), tc.attrib.get("name", "")
        if not safe(cn, name): raise ValueError("rerun test is not safely named")
        got.append((cn, name))
    if len(got) != len(set(got)) or set(got) != set(expected) or len(got) != len(expected):
        raise ValueError("rerun report does not name exactly the failed tests")
    for cn, name, tc, fs in orig:
        idx = list(tc).index(fs[0])
        fl = ET.Element("flakyFailure", dict(fs[0].attrib))
        fl.text = fs[0].text
        for extra in fs: tc.remove(extra)
        tc.insert(idx, fl)
    for e in [froot] + [x for x in froot.iter() if tag(x) == "testsuite"]:
        if "failures" in e.attrib: e.set("failures", "0")
        if "errors" in e.attrib: e.set("errors", "0")
    d = os.path.dirname(os.path.abspath(full_path))
    fd, tmp = tempfile.mkstemp(prefix=".junit-", suffix=".xml", dir=d)
    os.close(fd)
    try:
        ft.write(tmp, encoding="UTF-8", xml_declaration=True)
        os.replace(tmp, full_path)
    except BaseException:
        try: os.unlink(tmp)
        except OSError: pass
        raise
except Exception as e:
    print("ci-tests: rerun did not verify; leaving the original report: " + str(e), file=sys.stderr)
    sys.exit(1)
PY
  then
    echo "ci-tests: reran $count test(s) once: all passed; report rewritten as passed with flakyFailure: $names"
    full=0
  else
    echo "ci-tests: reran $count test(s) once: did not all pass or verify (exit $rerun); job fails as today: $names"
  fi
}
rerun_few_failures

[ "$full" -eq 0 ] || status=$full
exit "$status"
