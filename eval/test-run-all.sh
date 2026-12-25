#!/usr/bin/env bash
# Smoke test for eval/run-all.sh planning (RUN_ALL_DRY_RUN=1; no cargo, no
# API calls). Usage: bash eval/test-run-all.sh
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
out="$(CORPORA="crossfile linestep-terminator" CONFIGS="A-baseline" \
    RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1)"

grep -q "build: easy" <<<"$out"
grep -q "build: large" <<<"$out"
if grep -q "build: hard" <<<"$out"; then echo "FAIL: hard corpus built" >&2; exit 1; fi
grep -q "run: A-baseline crossfile 1" <<<"$out"
grep -q "run: A-baseline linestep-terminator 1" <<<"$out"

out="$(CORPORA="billing-py clean-multi-rs" CONFIGS="A-baseline" \
    RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1)"
grep -q "build: multi" <<<"$out"
if grep -q "build: easy" <<<"$out"; then echo "multi corpora must not build easy" >&2; exit 1; fi
grep -q "run: A-baseline clean-multi-rs 1" <<<"$out"
grep -q "run: A-baseline billing-py 1" <<<"$out"

out="$(CORPORA="real-hono-e9830c6b" CONFIGS="A-baseline" \
    RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1)"
grep -q "build: real" <<<"$out"
grep -q "run: A-baseline real-hono-e9830c6b 1" <<<"$out"
grep -q "needs: REVERA_MODEL_API_KEY" <<<"$out"

# a Responses endpoint config needs the model endpoint and credentials
out="$(CORPORA="real-hono-e9830c6b" CONFIGS="P1-glm" \
    RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1)"
grep -q "needs: REVERA_MODEL_BASE_URL" <<<"$out"
grep -q "needs: REVERA_MODEL_API_KEY" <<<"$out"

# an excluded (vetted-out) case is not a runnable corpus
if CORPORA="real-ripgrep-361698b9" RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1 2>/dev/null; then
    echo "FAIL: excluded case should be unknown" >&2
    exit 1
fi
if CONFIGS="bogus" RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1 2>/dev/null; then
    echo "FAIL: unknown config should exit non-zero" >&2
    exit 1
fi

if CORPORA="bogus" RUN_ALL_DRY_RUN=1 bash "$HERE/run-all.sh" 1 2>/dev/null; then
    echo "FAIL: unknown corpus should exit non-zero" >&2
    exit 1
fi

echo "run-all.sh planning OK"

# job pool: a failed job reaped while throttling still fails the matrix, every
# job still runs, and a caller's global VERA_HOME is not adopted
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/runner.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$REVERA_VERA_HOME" > "$RUNNER_OUT/$2-$4"
[ "$2" = "${RUNNER_FAIL:-}" ] && exit 3
sleep 0.5
EOF
pool() { # <fail-corpus> -> rc of run-all
    rm -rf "$tmp/out"; mkdir "$tmp/out"
    local rc=0
    env -u REVERA_VERA_HOME HOME="$tmp/home" VERA_HOME="$tmp/global-vera" RUNNER_OUT="$tmp/out" RUNNER_FAIL="$1" \
        RUN_ALL_RUNNER="$tmp/runner.sh" CORPORA="crossfile nullpath offbyone lockdrop" \
        CONFIGS="A-baseline" bash "$HERE/run-all.sh" 1 >/dev/null 2>&1 || rc=$?
    echo "$rc"
}
[ "$(pool "")" = 0 ] || { echo "FAIL: passing matrix reported failure" >&2; exit 1; }
[ "$(cat "$tmp/out/crossfile-1")" = "$tmp/home/.vera-revera" ] \
    || { echo "FAIL: run-all adopted the global VERA_HOME" >&2; exit 1; }
[ "$(pool crossfile)" = 1 ] || { echo "FAIL: early job failure was discarded" >&2; exit 1; }
[ "$(find "$tmp/out" -type f | wc -l)" -eq 4 ] || { echo "FAIL: not every job ran" >&2; exit 1; }
[ "$(pool lockdrop)" = 1 ] || { echo "FAIL: last job failure was discarded" >&2; exit 1; }
echo "run-all.sh job pool OK"
python3 "$HERE/test_score.py"
bash "$HERE/prs/test-run.sh"
