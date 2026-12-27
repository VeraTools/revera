#!/usr/bin/env bash
# Classifies a `revera review` or `revera index` exit into the Action's outcome and
# applies the fail-on policy. Used by action.yml; testable offline.
#
#   action-outcome.sh CODE REPORT_PATH FAIL_ON
#
# Writes status / report-path / findings to $GITHUB_OUTPUT (when set),
# appends the review or status summary to $GITHUB_STEP_SUMMARY (when set),
# and exits 0 or 1 according to FAIL_ON.
#   CODE 0 -> complete, 2 -> partial, anything else -> failed
#   (101 = Rust panic, 127 = binary missing, 137 = SIGKILL, ...)
# The report is only trusted for complete/partial runs, and for exit 1 when
# it says `failed` itself (no model call succeeded); a failed process never
# gets findings counted from whatever file happens to be on disk.
# A complete/partial exit whose report is missing or unreadable is
# classified failed: the outcome cannot be verified, so it is not reported.
# REPORT_PATH '-' is an index run without a report: 0 -> complete, all other
# codes -> failed; findings stay 0 and report-path stays empty.
set -euo pipefail

code=${1:?usage: action-outcome.sh CODE REPORT_PATH FAIL_ON}
report=${2:?usage: action-outcome.sh CODE REPORT_PATH FAIL_ON}
fail_on=${3:?usage: action-outcome.sh CODE REPORT_PATH FAIL_ON}

case "$code" in
  0) status=complete ;;
  2) status=partial ;;
  *) status=failed ;;
esac

report_out=""
findings=0
if [ "$report" = - ]; then
  if [ "$code" != 0 ]; then status=failed; fi
elif { [ "$status" != failed ] || [ "$code" = 1 ]; } && [ ! -L "$report" ] && [ -f "$report" ]; then
  if findings=$(python3 -I - "$report" "${GITHUB_STEP_SUMMARY:-}" "$status" <<'PY'
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as fh:
        rep = json.load(fh)
    if not isinstance(rep.get("findings"), list) or not isinstance(rep.get("plan", {}).get("summary_markdown"), str):
        raise ValueError("missing findings/plan.summary_markdown")
    failed = sys.argv[3] == "failed"
    if failed and rep.get("status") != "failed":
        sys.exit(1)  # not this failure's report
    accepted = [] if failed else [
        f
        for f in rep["findings"]
        if f.get("validation_status") == "accepted"
        and f.get("duplicate_of") is None
    ]
    summary_path = sys.argv[2]
    if summary_path:
        try:
            with open(summary_path, "a", encoding="utf-8") as sf:
                sf.write(rep["plan"]["summary_markdown"] + "\n")
        except OSError as e:
            # never echo the summary itself; the exit status is unchanged
            reason = e.strerror or type(e).__name__
            sys.stderr.write(f"revera: warning: could not append the review summary to GITHUB_STEP_SUMMARY: {reason}\n")
    print(len(accepted))
except Exception as e:
    sys.stderr.write(f"revera: cannot read report: {e}\n")
    sys.exit(1)
PY
  ); then
    report_out="$report"
  else
    if [ "$status" != failed ]; then
      echo "revera: process exited $code but the report at $report is unreadable" >&2
      status=failed
    fi
    findings=0
  fi
elif [ "$status" != failed ]; then
  echo "revera: process exited $code but no report at $report" >&2
  status=failed
fi

out=${GITHUB_OUTPUT:-/dev/null}
{
  echo "status=$status"
  echo "report-path=$report_out"
  echo "findings=$findings"
} >> "$out"

# A summary that cannot be written is a warning, never a different exit.
summary() {
  # shellcheck disable=SC2059 # callers pass the format string
  if ! printf "$@" 2>/dev/null >> "$GITHUB_STEP_SUMMARY"; then
    echo "revera: warning: could not append the status summary to GITHUB_STEP_SUMMARY" >&2
  fi
}
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  if [ "$report" = - ]; then
    summary '## Revera index\n\n**Status: %s** — revera exited %s; see the step log.\n' "$status" "$code"
  elif [ -z "$report_out" ]; then
    summary '## Revera review\n\n**Status: failed** — revera exited %s before writing a report; see the step log.\n' "$code"
  fi
fi

case "$status" in
  complete) echo "revera: complete, $findings finding(s)" ;;
  partial)  echo "revera: partial review (exit 2), $findings finding(s) so far" ;;
  failed)   echo "revera: run FAILED (exit $code)" >&2 ;;
esac

case "$fail_on" in
  failed)  [ "$status" = failed ] && exit 1; exit 0 ;;
  partial) [ "$status" != complete ] && exit 1; exit 0 ;;
  never)   exit 0 ;;
  *) echo "invalid fail-on: $fail_on (expected failed | partial | never)" >&2; exit 1 ;;
esac
