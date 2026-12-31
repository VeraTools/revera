#!/usr/bin/env bash
# eval/false-claims/run.sh OUT ARM.yaml [ARM.yaml ...]
# Each arm's validator judges the 14 false claims; prints accepted and rejected
# counts per corpus and arm. Needs PyYAML and the credentials the arms name.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
EVAL="$(dirname "$HERE")"
OUT="$1"
shift
mkdir -p "$OUT"
have() { for c in "$@"; do [ -d "$EVAL/corpus/$c" ] || return 1; done; }
have clean-refactor || bash "$EVAL/build-corpus.sh" >/dev/null
have clean-signature clean-dead-helper || bash "$EVAL/build-corpus-hard.sh" >/dev/null
have clean-multi-py clean-multi-rs || bash "$EVAL/build-corpus-multi.sh" >/dev/null
pids=()
for claims in "$HERE"/clean-*.json; do
    c="$(basename "$claims" .json)"
    python3 "$EVAL/frozen.py" --candidates "$claims" --truth "$HERE/truth.json" \
        --repo "$EVAL/corpus/$c" --base base --head head --out "$OUT/$c" "$@" \
        >"$OUT/$c.jsonl" 2>"$OUT/$c.log" &
    pids+=("$!")
done
failed=0
for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
python3 -I - "$OUT" <<'PY'
import json, sys
from pathlib import Path

for path in sorted(Path(sys.argv[1]).glob("clean-*.jsonl")):
    for row in map(json.loads, path.read_text().splitlines()):
        if "score" not in row:
            print(f"{path.stem:18} {row['arm']:14} no report (exit {row['exit']})")
            continue
        s = row["score"]
        # accepted is accepted, also when the arm would not publish it
        accepted = s["false_accepted"] + s["false_below_threshold"]
        print(f"{path.stem:18} {row['arm']:14} accepted {accepted} "
              f"rejected {s['false_rejected']} uncertain {s['false_uncertain']} "
              f"failed {s['failures']}")
PY
[ "$failed" -eq 0 ] || { echo "a comparison failed; see $OUT/*.log" >&2; exit 1; }
