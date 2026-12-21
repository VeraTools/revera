#!/usr/bin/env bash
# Routes supported GitHub events to review or index mode for action.yml.
#
#   action-mode.sh EVENT_NAME
set -euo pipefail

event=${1:?usage: action-mode.sh EVENT_NAME}
# These paths are used by cache restore and report cleanup before the Rust
# filesystem checks run. Never follow a link supplied by the checkout.
for path in .revera .vera .revera/vera-cache.json .revera/report.json; do
  if [[ -L "$path" ]]; then
    echo "revera: refusing symlink at $path" >&2
    exit 1
  fi
done
if [[ -e .revera/report.json && ! -f .revera/report.json ]]; then
  echo "revera: refusing non-regular path at .revera/report.json" >&2
  exit 1
fi
case "$event" in
  pull_request|pull_request_target) echo review ;;
  push|schedule|workflow_dispatch) echo index ;;
  *)
    echo "revera: unsupported event: $event (supported: pull_request, pull_request_target, push, schedule, workflow_dispatch)" >&2
    exit 1
    ;;
esac
