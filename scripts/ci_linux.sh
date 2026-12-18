#!/usr/bin/env bash
set -euo pipefail
[[ "$(uname -s)" == Linux ]] || { echo 'Linux required' >&2; exit 1; }
cd "$(dirname "$0")/.."
if [[ "${1:-}" == --quiet ]]; then
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    ./scripts/ci.sh >"$log" 2>&1 || { tail -100 "$log"; exit 1; }
    grep -E '^(test result:|==========)' "$log"
else
    exec ./scripts/ci.sh
fi
