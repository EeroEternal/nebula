#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
bin="${NEBULA_BIN_DIR:-$root/target/release}"
data="$(mktemp -d)"
pids=()
cleanup() {
  for pid in "${pids[@]}"; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "$data"
}
trap cleanup EXIT

peers="1=http://127.0.0.1:12379,2=http://127.0.0.1:12380,3=http://127.0.0.1:12381"
for id in 1 2 3; do
  "$bin/metad" --node-id "$id" --peers "$peers" --listen "127.0.0.1:$((12378+id))" \
    --data-dir "$data/$id" &
  pids+=("$!")
done

meta() {
  "$root/scripts/meta_ctl.py" --endpoints="nebula://127.0.0.1:$((12379+$1))" "${@:2}"
}

check_commit() {
  local value="$1" deadline=$((SECONDS+20)) i replicated
  while (( SECONDS < deadline )); do
    for pid in "${pids[@]}"; do
      kill -0 "$pid" || return 1
    done
    if meta 0 put /ha-drill/ping "$value"; then
      replicated=1
      for i in "${!pids[@]}"; do
        [[ "$(meta "$i" get /ha-drill/ping)" == "$value" ]] || replicated=0
      done
      if (( replicated )); then return 0; fi
    fi
    sleep 0.5
  done
  echo "Raft failed to replicate $value" >&2
  return 1
}

check_commit before
kill "${pids[2]}"
wait "${pids[2]}" || true
unset 'pids[2]'
check_commit after
