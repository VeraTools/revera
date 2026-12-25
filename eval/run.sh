#!/usr/bin/env bash
# eval/run.sh CONFIG CORPUS [REPS]
# Fresh copy of eval/corpus/$CORPUS (with its warm .vera index) into a temp
# dir per rep, checkout head, run revera review --force, score into
# eval/results.jsonl.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
CONFIG_NAME="$1"; CORPUS="$2"; REPS="${3:-1}"
REP_START="${4:-1}"
CONFIG="$HERE/configs/${CONFIG_NAME}.yaml"
SRC="$HERE/corpus/$CORPUS"
BIN="${REVERA_BIN:-$ROOT/target/debug/revera}"
RESULTS="$HERE/results.jsonl"
REPORTS="$HERE/reports"

export PATH="$HOME/.local/bin:$PATH"
export REVERA_VERA_HOME="${REVERA_VERA_HOME:-${VERA_HOME:-$HOME/.vera-revera}}"
export VERA_HOME="$REVERA_VERA_HOME"

[ -f "$CONFIG" ] || { echo "no config $CONFIG" >&2; exit 1; }
[ -d "$SRC" ] || { echo "no corpus $SRC" >&2; exit 1; }
mkdir -p "$REPORTS"

TMP=""
trap '[ -n "$TMP" ] && rm -rf "$TMP"' EXIT

append_locked() {
    python3 -I - "$1" "$2" <<'PY'
import fcntl, sys
dst, src = sys.argv[1:3]
with open(src, "rb") as sf:
    data = sf.read()
with open(dst, "ab") as df:
    fcntl.flock(df.fileno(), fcntl.LOCK_EX)
    df.write(data)
    df.flush()
    fcntl.flock(df.fileno(), fcntl.LOCK_UN)
PY
}

REP_END=$((REP_START + REPS - 1))
for rep in $(seq "$REP_START" "$REP_END"); do
    TMP="$(mktemp -d)"
    cp -a "$SRC" "$TMP/repo"
    git -C "$TMP/repo" checkout -q head 2>/dev/null || true
    rm -f "$TMP/repo/.revera/state.json"
    OUT="$TMP/repo/report.json"
    # the head commit message stands in for the PR title and description
    # (EVAL_PR_INTENT=0 restores the old placeholder title and no body)
    TITLE="eval $CORPUS"
    : > "$TMP/body.md"
    if [ "${EVAL_PR_INTENT:-1}" != 0 ]; then
        TITLE="$(git -C "$TMP/repo" log -1 --format=%s head)"
        git -C "$TMP/repo" log -1 --format=%b head > "$TMP/body.md"
    fi
    "$BIN" review --repo "$TMP/repo" --base base --head head \
        --config "$CONFIG" --title "$TITLE" --body-file "$TMP/body.md" --force \
        --out "$OUT" > "$TMP/stdout.txt" 2> "$TMP/stderr.log"
    RC=$?
    cp "$TMP/stderr.log" "$REPORTS/${CONFIG_NAME}-${CORPUS}-${rep}.stderr.log"
    TRUTH="$SRC/truth.json"
    [ -f "$TRUTH" ] || TRUTH="$HERE/large/truth/$CORPUS.json"
    [ -f "$TRUTH" ] || TRUTH="$HERE/real/truth/$CORPUS.json"
    DIFF_LINES="$(git -C "$TMP/repo" diff --numstat base head 2>/dev/null \
        | awk '$1 != "-" { n += $1 + $2 } END { print n + 0 }')"
    if [ -f "$OUT" ]; then
        cp "$OUT" "$REPORTS/${CONFIG_NAME}-${CORPUS}-${rep}.json"
        SCORE_RC=0
        python3 -I "$HERE/score.py" "$OUT" "$TRUTH" \
            "$CONFIG_NAME" "$CORPUS" "$rep" "$DIFF_LINES" > "$TMP/row.json" 2> "$TMP/score.stderr.log" || SCORE_RC=$?
        if [ "$SCORE_RC" -eq 0 ] && [ -s "$TMP/row.json" ]; then
            append_locked "$RESULTS" "$TMP/row.json"
        else
            echo "score.py failed (exit $SCORE_RC): $CONFIG_NAME $CORPUS rep $rep" >&2
            cat "$TMP/score.stderr.log" >&2
            python3 -I - "$CONFIG_NAME" "$CORPUS" "$rep" "$RC" "$SCORE_RC" "$TMP/score.stderr.log" <<'PY' > "$TMP/row.json"
import json, sys
config, corpus, rep, rc, score_rc, errlog = sys.argv[1:7]
err = open(errlog).read()[-300:]
print(json.dumps({"config": config, "corpus": corpus, "rep": int(rep),
    "status": "failed", "reason": f"score.py exited {score_rc} (review exited {rc}): {err}",
    "tp": 0, "fp": 0, "fn": -1, "requests": 0, "prompt_tokens": 0,
    "completion_tokens": 0, "cached_prompt_tokens": 0,
    "cache_write_tokens": 0, "cache_hit_rate": None,
    "wall_ms": 0, "est_cost": 0}))
PY
            append_locked "$RESULTS" "$TMP/row.json"
        fi
    else
        python3 -I - "$CONFIG_NAME" "$CORPUS" "$rep" "$RC" "$TMP/stderr.log" <<'PY' > "$TMP/row.json"
import json, sys
config, corpus, rep, rc, errlog = sys.argv[1:6]
err = open(errlog).read()[-300:]
print(json.dumps({"config": config, "corpus": corpus, "rep": int(rep),
    "status": "failed", "reason": f"review exited {rc}: {err}",
    "tp": 0, "fp": 0, "fn": -1, "requests": 0, "prompt_tokens": 0,
    "completion_tokens": 0, "cached_prompt_tokens": 0,
    "cache_write_tokens": 0, "cache_hit_rate": None,
    "wall_ms": 0, "est_cost": 0}))
PY
        append_locked "$RESULTS" "$TMP/row.json"
    fi
    rm -rf "$TMP"
    TMP=""
done
