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
  cargo nextest run --offline --locked --profile ci --cargo-quiet "$@"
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
[ "$full" -eq 0 ] || status=$full
exit "$status"
