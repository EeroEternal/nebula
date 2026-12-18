#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
image=${1:?usage: scripts/build_cli_image.sh IMAGE:TAG}
deps=$(mktemp -d)
trap 'rm -rf "$deps"' EXIT
cargo vendor --locked "$deps/vendor" | sed 's|^directory = .*|directory = "/deps/vendor"|' > "$deps/config.toml"
test -s "$deps/config.toml"
docker build --build-context "deps=$deps" -f deploy/Dockerfile -t "$image" .
