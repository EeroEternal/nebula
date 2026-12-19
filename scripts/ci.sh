#!/usr/bin/env bash
# Local CI — replaces the removed GitHub Actions workflow (.github/workflows/ci.yml).
#
# Usage (from repo root or anywhere):
#   ./scripts/ci.sh
#   RUN_SMOKE=1 ./scripts/ci.sh
#
# Jobs (CLI-first backend + docs/skills gates):
#   1. cargo fmt --check
#   2. cargo clippy --all-targets -- -D warnings
#   3. cargo test --workspace --all-targets
#   4. ./scripts/check_openapi_control.sh
#   5. ./scripts/check_agents_budget.sh (AGENTS.md 80-line cap)
#   6. Python benchmark protocol tests (standard library only)
#   7. (optional) release-build gateway/router + ./scripts/ci_smoke.sh
#
# Env:
#   RUN_SMOKE=1   also build release binaries and run mock-engine smoke
#                 (uses a local metad process, see scripts/ci_smoke.sh)
#   RUN_HA_QUOTA=1 also run the two-Gateway cluster-quota drill
#                 (needs MetaStore/meta_ctl.py on PATH, see scripts/ha_quota_drill.sh)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo not found (install rustup; toolchain is pinned in rust-toolchain.toml)" >&2
  exit 1
fi

echo "========== cargo fmt --check =========="
cargo fmt --check

echo "========== cargo clippy =========="
cargo clippy --all-targets -- -D warnings

echo "========== cargo test --workspace =========="
cargo test --workspace --all-targets -- --nocapture

echo "========== openapi-control =========="
./scripts/check_openapi_control.sh

echo "========== AGENTS.md budget =========="
./scripts/check_agents_budget.sh

echo "========== benchmark protocol tests =========="
python3 -m unittest discover -s scripts/benchmark -p 'test_*.py'

if [ "${RUN_HA_QUOTA:-0}" = "1" ]; then
  echo "========== HA cluster-quota drill (issue #68, needs MetaStore on PATH) =========="
  cargo build -p gateway
  ./scripts/ha_quota_drill.sh
fi

if [ "${RUN_SMOKE:-0}" = "1" ]; then
  echo "========== smoke (mock engine) =========="
  cargo build --release -p gateway -p router -p meta
  ./scripts/ci_smoke.sh
  bash scripts/test_meta_quorum.sh
fi

echo "========== local CI ok =========="
