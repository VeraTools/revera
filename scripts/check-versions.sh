#!/usr/bin/env bash
set -euo pipefail

cargo_version=$(
  sed -n '/^\[package\]/,/^\[/ s/^version = "\([^"]*\)"/\1/p' Cargo.toml |
    head -n 1
)
action_version=$(
  sed -n '/^  revera-version:/,/^  [^ ]/ s/^    default: "\([^"]*\)"/\1/p' action.yml |
    head -n 1
)

if [[ -z "$cargo_version" || -z "$action_version" ]]; then
  echo "could not determine Cargo or Action Revera version" >&2
  exit 1
fi

if [[ "$cargo_version" != "$action_version" ]]; then
  echo "Revera version mismatch: Cargo.toml=$cargo_version action.yml=$action_version" >&2
  exit 1
fi

echo "Revera versions match: $cargo_version"

# Every place that installs or documents the default Vera must agree with the
# Action's `vera-version` default.
vera_version=$(
  sed -n '/^  vera-version:/,/^  [^ ]/ s/^    default: "\([^"]*\)"/\1/p' action.yml |
    head -n 1
)
if [[ -z "$vera_version" ]]; then
  echo "could not determine the Action's Vera version" >&2
  exit 1
fi
mismatch=0
pins=0
while IFS= read -r line; do
  [[ -z "$line" ]] && continue
  pins=$((pins + 1))
  found=${line##*install-vera.sh }
  found=${found%% *}
  if [[ "$found" != "$vera_version" ]]; then
    echo "Vera version mismatch: ${line%%:*} installs $found, action.yml=$vera_version" >&2
    mismatch=1
  fi
done < <(grep -Ho 'scripts/install-vera.sh [^ ]*' .github/workflows/ci.yml .github/workflows/self-review.yml || true)
if [[ "$pins" == 0 ]]; then
  echo "no Vera install pins found in ci.yml or self-review.yml" >&2
  mismatch=1
fi
self_review=$(sed -n 's/^  version: "\([^"]*\)"/\1/p' .github/revera-self-review.yaml)
if [[ "$self_review" != "$vera_version" ]]; then
  echo "Vera version mismatch: .github/revera-self-review.yaml=$self_review action.yml=$vera_version" >&2
  mismatch=1
fi
for doc in docs/configuration.md docs/action.md; do
  if ! grep -qF "| \`vera-version\` | \`$vera_version\` |" "$doc"; then
    echo "Vera version mismatch: $doc does not list vera-version $vera_version" >&2
    mismatch=1
  fi
done
docker_vera_version=$(sed -n 's/^ARG VERA_VERSION=\([^[:space:]]*\)$/\1/p' Dockerfile)
if [[ "$docker_vera_version" != "$vera_version" ]]; then
  echo "Vera version mismatch: Dockerfile=${docker_vera_version:-missing} action.yml=$vera_version" >&2
  mismatch=1
fi
if [[ "$mismatch" != 0 ]]; then
  exit 1
fi
echo "Vera versions match: $vera_version"
