#!/bin/sh
# microforge's CI tests step (mf-l2is): the tests a job failed before first, then the suite.
#
# mf may hand the job MF_PRIOR_FAILURES, a JSON Lines file naming tests it failed before, and
# MF_BISECT=1 on a merge queue bisect retest (docs/manual.md, "Prior failures", mf-zgot). Then:
#   1. every named test runs first, all of them, reporting each failure (no fail-fast); a name the
#      suite no longer has is skipped;
#   2. on a bisect retest, if any of them still failed, the job stops there, failing;
#   3. otherwise the full suite runs as it always did.
# With neither variable, or a file with no usable line, only step 3 runs. The end-to-end tests are
# left out of both passes when deploy/e2e-needed.sh says the branch can't affect them (mf-8sr.2).
#
# Reports: the last pass's JUnit report is $MF_OUT/artifacts/junit.xml; a first pass that failed
# but was followed by the full suite also leaves its own report under
# $MF_OUT/artifacts/prior-failures/, so mf (which reads every junit.xml under $MF_OUT) sees every
# failure. The job fails if either pass failed: stopping early never turns a failure into a pass.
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

if sh deploy/e2e-needed.sh; then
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

# nextest [ARG...]: one run of the ci profile, its JUnit report fresh.
nextest() {
  rm -f "$report"
  # --no-fail-fast whatever the branch's .config/nextest.toml profile says, so it can't hide a failure from the rerun.
  cargo nextest run --offline --locked --no-fail-fast --profile ci --cargo-quiet "$@"
}

# One filterset term per usable line: an object whose name (and classname, when it has one) is
# made of characters a Rust test path has. Anything else is skipped, so a garbled line or file
# can't break the filter, only leave it shorter.
prior=""
if [ -n "${MF_PRIOR_FAILURES:-}" ] && ! command -v jq >/dev/null 2>&1; then
  echo "ci-tests: no jq to read MF_PRIOR_FAILURES with; running the full suite"
elif [ -n "${MF_PRIOR_FAILURES:-}" ] && [ -r "$MF_PRIOR_FAILURES" ]; then
  prior=$(jq -R -r '
    fromjson? | select(type == "object")
    | select((.name | type) == "string" and (.name | test("^[A-Za-z0-9_:]+$")))
    | if (.classname | type) == "string" and (.classname | test("^[A-Za-z0-9_:/-]+$"))
      then "(binary_id(=\(.classname)) & test(=\(.name)))"
      else "test(=\(.name))" end' "$MF_PRIOR_FAILURES" 2>/dev/null | LC_ALL=C sort -u | paste -sd'|' - | sed 's/|/ | /g')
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
  if [ "$first" -ne 0 ]; then
    status=$first
    if [ "${MF_BISECT:-}" = 1 ]; then
      echo "ci-tests: bisect retest: a test that failed before still fails; stopping before the full suite"
      keep "$out/junit.xml"
      exit "$status"
    fi
    keep "$out/prior-failures/junit.xml"
    echo "ci-tests: first pass failed (exit $first); running the full suite to the end"
  else
    echo "ci-tests: first pass: every test that failed before passed; running the full suite"
  fi
fi

echo "ci-tests: full suite${scope:+ ($scope)}"
full=0
if [ -n "$scope" ]; then
  nextest -E "$scope" || full=$?
else
  nextest || full=$?
fi
keep "$out/junit.xml"
sh deploy/ci-units.sh || true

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
  if ! command -v python3 >/dev/null 2>&1 || ! python3 -c 'import xml.etree.ElementTree' >/dev/null 2>&1; then
    echo "ci-tests: no usable python3 for a flaky rerun; job fails as today"
    return 0
  fi
  if ! pre=$(python3 - "$out/junit.xml" <<'PY'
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
    if len(items) > 3: raise ValueError(f"{len(items)} failed tests (more than 3)")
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
