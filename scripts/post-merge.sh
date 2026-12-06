#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "Building Nebula CLI & Meta daemon..."
(cd "${ROOT_DIR}" && cargo build -p nebula-cli -p nebula-meta --release)

echo "Post-merge setup complete."
