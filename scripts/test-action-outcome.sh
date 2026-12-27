#!/usr/bin/env bash
# Offline tests for action-outcome.sh and action-mode.sh: event routing,
# exit-code classification, fail-on policy, stale/corrupt report handling.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

good="$tmp/good.json"
cat > "$good" <<'EOF'
{"status":"complete","plan":{"summary_markdown":"## Revera review\n"},"findings":[
  {"validation_status":"accepted"},
  {"validation_status":"accepted","duplicate_of":"0123456789ab"},
  {"validation_status":"rejected"},
  {"validation_status":"accepted"}
]}
EOF
missing="$tmp/missing.json"
corrupt="$tmp/corrupt.json"
echo '{not json' > "$corrupt"

fails=0
# run CODE REPORT FAIL_ON -> sets $rc and $out (GITHUB_OUTPUT contents)
run() {
    local o="$tmp/out.txt"
    : > "$o"
    set +e
    GITHUB_OUTPUT="$o" "$HERE/action-outcome.sh" "$1" "$2" "$3" >/dev/null 2>&1
    rc=$?
    set -e
    out=$(cat "$o")
}
expect() { # <desc> <rc> <status> <findings> <report-path>
    local desc="$1" want_rc="$2" want_status="$3" want_findings="$4" want_report="$5"
    local got_status got_findings got_report
    got_status=$(sed -n 's/^status=//p' <<<"$out")
    got_findings=$(sed -n 's/^findings=//p' <<<"$out")
    got_report=$(sed -n 's/^report-path=//p' <<<"$out")
    if [ "$rc" != "$want_rc" ] || [ "$got_status" != "$want_status" ] \
        || [ "$got_findings" != "$want_findings" ] || [ "$got_report" != "$want_report" ]; then
        echo "FAIL: $desc -> rc=$rc status=$got_status findings=$got_findings report=$got_report" >&2
        fails=$((fails + 1))
    fi
}

# classification with fail-on: failed
run 0 "$good" failed;   expect "0/failed"   0 complete 2 "$good"
run 2 "$good" failed;   expect "2/failed"   0 partial  2 "$good"
run 1 "$good" failed;   expect "1/failed"   1 failed   0 ""
run 101 "$good" failed; expect "101/failed" 1 failed   0 ""
run 127 "$good" failed; expect "127/failed" 1 failed   0 ""
run 137 "$good" failed; expect "137/failed" 1 failed   0 ""

# exit 1 with a report that says failed (no model call succeeded): the report
# is kept for its reason, and never counts findings
failed_report="$tmp/failed.json"
printf '%s\n' '{"status":"failed","plan":{"summary_markdown":"## Revera review\n\nauthentication failed\n"},"findings":[{"validation_status":"accepted"}]}' > "$failed_report"
run 1 "$failed_report" failed;  expect "1/failed-report" 1 failed 0 "$failed_report"
run 1 "$failed_report" partial; expect "1/failed-report/partial" 1 failed 0 "$failed_report"
run 1 "$failed_report" never;   expect "1/failed-report/never" 0 failed 0 "$failed_report"
run 137 "$failed_report" failed; expect "137/failed-report" 1 failed 0 ""
ln -s "$failed_report" "$tmp/failed-link.json"
run 1 "$tmp/failed-link.json" failed; expect "1/failed-symlink" 1 failed 0 ""
run 1 "$corrupt" failed; expect "1/corrupt" 1 failed 0 ""
: > "$tmp/failed-summary"
GITHUB_STEP_SUMMARY="$tmp/failed-summary" GITHUB_OUTPUT="$tmp/out.txt" \
    "$HERE/action-outcome.sh" 1 "$failed_report" never >/dev/null 2>&1
if ! grep -qx 'authentication failed' "$tmp/failed-summary" || grep -q 'before writing a report' "$tmp/failed-summary"; then
    echo "FAIL: failed review reason not in the step summary" >&2
    fails=$((fails + 1))
fi

# fail-on: partial fails anything but complete
run 0 "$good" partial;  expect "0/partial"  0 complete 2 "$good"
run 2 "$good" partial;  expect "2/partial"  1 partial  2 "$good"
run 137 "$good" partial; expect "137/partial" 1 failed 0 ""

# fail-on: never always passes but reports truthfully
run 1 "$good" never;    expect "1/never"    0 failed   0 ""
run 2 "$good" never;    expect "2/never"    0 partial  2 "$good"

# invalid policy
run 0 "$good" sometimes; [ "$rc" = 1 ] || { echo "FAIL: invalid fail-on accepted" >&2; fails=$((fails + 1)); }

# exit 0 without a report is not a complete review
run 0 "$missing" failed; expect "0/no-report" 1 failed 0 ""
run 2 "$missing" never;  expect "2/no-report" 0 failed 0 ""
ln -s "$good" "$tmp/link.json"
run 0 "$tmp/link.json" failed; expect "0/symlink" 1 failed 0 ""

# corrupt or shape-less report: the outcome cannot be verified -> failed,
# no findings, no report path
run 0 "$corrupt" failed; expect "0/corrupt" 1 failed 0 ""
run 2 "$corrupt" never;  expect "2/corrupt" 0 failed 0 ""
shapeless="$tmp/shapeless.json"
echo '{"findings": "nope"}' > "$shapeless"
run 0 "$shapeless" failed; expect "0/shapeless" 1 failed 0 ""
nonobj="$tmp/nonobj.json"
printf '%s\n' '{"findings": [null], "plan": {"summary_markdown": "## Revera review\n"}}' > "$nonobj"
run 0 "$nonobj" failed; expect "0/non-object-finding" 1 failed 0 ""
mkdir "$tmp/dir-report.json"
run 0 "$tmp/dir-report.json" failed; expect "0/dir-report" 1 failed 0 ""

# Index runs have no report, never findings, and only exit 0 is complete.
run 0 - failed;  expect "index/0/failed" 0 complete 0 ""
run 0 - partial; expect "index/0/partial" 0 complete 0 ""
run 1 - failed;  expect "index/1/failed" 1 failed 0 ""
run 1 - never;   expect "index/1/never" 0 failed 0 ""
run 2 - partial; expect "index/2/partial" 1 failed 0 ""
run 137 - never; expect "index/137/never" 0 failed 0 ""

# The step summary must not describe a successful index as a failed review.
GITHUB_STEP_SUMMARY="$tmp/summary" GITHUB_OUTPUT="$tmp/out.txt" \
    "$HERE/action-outcome.sh" 0 - failed >/dev/null
if ! grep -q 'Status: complete' "$tmp/summary" || grep -q 'Status: failed' "$tmp/summary"; then
    echo "FAIL: successful index summary" >&2
    fails=$((fails + 1))
fi

# Complete reviews append the plan's summary_markdown to GITHUB_STEP_SUMMARY.
: > "$tmp/review-summary"
GITHUB_STEP_SUMMARY="$tmp/review-summary" GITHUB_OUTPUT="$tmp/out.txt" \
    "$HERE/action-outcome.sh" 0 "$good" failed >/dev/null
if ! grep -qx '## Revera review' "$tmp/review-summary"; then
    echo "FAIL: complete review summary_markdown not appended" >&2
    fails=$((fails + 1))
fi

# An unwritable step summary warns without echoing its content and keeps the
# outcome and exit status.
private="$tmp/private.json"
printf '%s\n' '{"plan":{"summary_markdown":"PRIVATE-SUMMARY-TEXT"},"findings":[{"validation_status":"accepted"}]}' > "$private"
mkdir "$tmp/summary-dir"
for args in "0 $private failed" "0 - failed" "1 $missing never"; do
    set +e
    # shellcheck disable=SC2086
    GITHUB_STEP_SUMMARY="$tmp/summary-dir" GITHUB_OUTPUT="$tmp/out.txt" \
        "$HERE/action-outcome.sh" $args >"$tmp/stdout" 2>"$tmp/stderr"
    rc=$?
    set -e
    if [ "$rc" != 0 ] || ! grep -q 'warning: could not append' "$tmp/stderr" \
        || grep -q 'PRIVATE-SUMMARY-TEXT' "$tmp/stderr" "$tmp/stdout"; then
        echo "FAIL: unwritable summary ($args) -> rc=$rc: $(cat "$tmp/stderr")" >&2
        fails=$((fails + 1))
    fi
done

mkdir "$tmp/checkout"
cd "$tmp/checkout"
for path in .revera .vera .revera/vera-cache.json .revera/report.json; do
    mkdir -p "$(dirname "$path")"
    ln -s "$tmp/missing" "$path"
    if "$HERE/action-mode.sh" pull_request >/dev/null 2>&1; then
        echo "FAIL: accepted symlink at $path" >&2
        fails=$((fails + 1))
    fi
    rm "$path"
done
for event in pull_request pull_request_target push schedule workflow_dispatch; do
    case "$event" in pull_request*) want=review ;; *) want=index ;; esac
    if ! mode=$("$HERE/action-mode.sh" "$event") || [ "$mode" != "$want" ]; then
        echo "FAIL: event $event should route to $want" >&2
        fails=$((fails + 1))
    fi
done
if "$HERE/action-mode.sh" merge_group >"$tmp/mode" 2>"$tmp/error"; then
    echo "FAIL: unsupported event accepted" >&2
    fails=$((fails + 1))
elif [ -s "$tmp/mode" ] || ! grep -q merge_group "$tmp/error"; then
    echo "FAIL: unsupported event diagnostic" >&2
    fails=$((fails + 1))
fi
for event in pull_request pull_request_target push schedule workflow_dispatch; do
    if ! grep -q "$event" "$tmp/error"; then
        echo "FAIL: diagnostic omits supported event $event" >&2
        fails=$((fails + 1))
    fi
done

if [ "$fails" -ne 0 ]; then
    echo "action-outcome.sh: $fails failure(s)" >&2
    exit 1
fi
echo "action-outcome.sh and action-mode.sh OK"
