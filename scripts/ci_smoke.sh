#!/usr/bin/env bash
# CPU smoke with local metad, gateway, router and mock engines.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${NEBULA_BIN_DIR:-$ROOT/target/release}"
mkdir -p "$ROOT/logs"
NEBULA_META_ENDPOINT="${NEBULA_META_ENDPOINT:-nebula://127.0.0.1:2380}"
META_HTTP="${META_HTTP:-http://127.0.0.1:2380}"
META_CTL="$ROOT/scripts/meta_ctl.py"
MOCK_PORT="${MOCK_PORT:-18999}"
MODEL_UID="${MODEL_UID:-ci_mock_model}"
MODEL_NAME="${MODEL_NAME:-ci/mock-model}"
SERVED_NAME="${SERVED_NAME:-ci-mock-model}"
GATEWAY="${GATEWAY:-http://127.0.0.1:8081}"
ROUTER="${ROUTER:-http://127.0.0.1:18081}"
META_DATA="$(mktemp -d)"
RUN_CANCEL_SSE="${RUN_CANCEL_SSE:-1}"
# Pre-first-byte retry gate (issue #42): a second mock that stalls before any frame.
RETRY_MODEL="${RETRY_MODEL:-ci_retry_model}"
MOCK_STALL_PORT="${MOCK_STALL_PORT:-18998}"
CURL_MAX="${CURL_MAX:-30}"

PIDS=()
pass=0
fail=0

ok()  { echo "[OK] $*"; pass=$((pass + 1)); }
bad() { echo "[FAIL] $*"; fail=$((fail + 1)); }

meta_cmd() {
  "$META_CTL" --endpoints="$NEBULA_META_ENDPOINT" "$@"
}

wait_http() {
  local url="$1" label="$2" deadline=$((SECONDS + ${3:-60}))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if curl -sf --max-time 5 "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  bad "timeout waiting for $label ($url)"
  return 1
}

cleanup() {
  for pid in "${PIDS[@]:-}"; do
    kill "$pid" 2>/dev/null || true
  done
  sleep 1
  for pid in "${PIDS[@]:-}"; do
    kill -9 "$pid" 2>/dev/null || true
  done
  rm -rf "$META_DATA"
}
trap cleanup EXIT

now_ms() {
  python3 -c 'import time; print(int(time.time()*1000))'
}

need_bin() {
  local name="$1"
  if [ ! -x "$BIN/$name" ]; then
    echo "missing $BIN/$name — run: cargo build --release -p ${name#nebula-}" >&2
    exit 1
  fi
}

echo "========== CI smoke (mock engine) =========="

need_bin router
need_bin gateway
need_bin metad

echo "--- built-in MetaStore (metad) ---"
start_meta() {
  "$BIN/metad" --listen 127.0.0.1:2380 --data-dir "$META_DATA" >>"$ROOT/logs/ci-metad.log" 2>&1 &
  meta_pid=$!
  PIDS+=("$meta_pid")
  wait_http "$META_HTTP/healthz" metad 90
  kill -0 "$meta_pid"
}
: >"$ROOT/logs/ci-metad.log"
start_meta
meta_cmd put /ci/restart "$meta_pid" >/dev/null
previous_pid=$meta_pid
kill "$meta_pid"
wait "$meta_pid" || true
PIDS=()
start_meta
[[ "$(meta_cmd get /ci/restart)" == "$previous_pid" ]] || { echo "WAL recovery failed"; exit 1; }
ok "MetaStore recovered WAL after restart"
ok "MetaStore ready"

echo "--- mock engine ---"
python3 "$ROOT/scripts/mock_openai_engine.py" "$MOCK_PORT" 127.0.0.1 &
PIDS+=("$!")
MOCK_URL="http://127.0.0.1:${MOCK_PORT}"
wait_http "$MOCK_URL/health" "mock engine" 30
ok "mock engine ready"

# Same engine, but it accepts the request and never sends a frame.
MOCK_STALL_FIRST=1 python3 "$ROOT/scripts/mock_openai_engine.py" "$MOCK_STALL_PORT" 127.0.0.1 &
PIDS+=("$!")
MOCK_STALL_URL="http://127.0.0.1:${MOCK_STALL_PORT}"
wait_http "$MOCK_STALL_URL/health" "stalling mock engine" 30
ok "stalling mock engine ready"

echo "--- seed MetaStore ---"
TS="$(now_ms)"
SPEC=$(cat <<EOF
{"model_uid":"$MODEL_UID","model_name":"$MODEL_NAME","model_source":"local","engine_type":"vllm","config":{"served_model_name":"$SERVED_NAME"},"created_at_ms":$TS,"updated_at_ms":$TS}
EOF
)
DEPLOY=$(cat <<EOF
{"model_uid":"$MODEL_UID","desired_state":"running","replicas":1,"version":1,"updated_at_ms":$TS}
EOF
)
PLAN=$(cat <<EOF
{"model_uid":"$MODEL_UID","model_name":"$MODEL_NAME","version":1,"updated_at_ms":$TS,"leader_epoch":1,"assignments":[{"replica_id":0,"node_id":"ci-node","engine_config_path":"/tmp/ci.yaml","port":$MOCK_PORT,"engine_type":"vllm"}]}
EOF
)
EP=$(cat <<EOF
{"model_uid":"$MODEL_UID","replica_id":0,"plan_version":1,"node_id":"ci-node","endpoint_kind":"native_http","api_flavor":"openai","status":"ready","last_heartbeat_ms":$TS,"base_url":"$MOCK_URL"}
EOF
)
meta_cmd put "/models/$MODEL_UID/spec" "$SPEC" >/dev/null
meta_cmd put "/deployments/$MODEL_UID" "$DEPLOY" >/dev/null
meta_cmd put "/placements/$MODEL_UID" "$PLAN" >/dev/null
meta_cmd put "/endpoints/$MODEL_UID/0" "$EP" >/dev/null
ok "seeded spec/deployment/placement/endpoint"

echo "--- start control plane ---"
# Short per-phase deadlines: the stalled-stream case below must not wait 60s/120s.
env NEBULA_AUTH_DISABLED=1 \
    NEBULA_PROXY_FIRST_BYTE_TIMEOUT_MS=1500 \
    NEBULA_PROXY_STREAM_IDLE_TIMEOUT_MS=1500 \
    "$BIN/router" \
  --listen-addr 127.0.0.1:18081 \
  --meta-endpoint "$NEBULA_META_ENDPOINT" \
  --model-uid "$MODEL_UID" >"$ROOT/logs/ci-router.log" 2>&1 &
PIDS+=("$!")

env NEBULA_AUTH_DISABLED=1 "$BIN/gateway" \
  --listen-addr 127.0.0.1:8081 \
  --router-url "$ROUTER" \
  --meta-endpoint "$NEBULA_META_ENDPOINT" >"$ROOT/logs/ci-gateway.log" 2>&1 &
PIDS+=("$!")

sleep 5
wait_http "$ROUTER/healthz" "router" 30 || true
wait_http "$GATEWAY/healthz" "gateway" 30 || true
echo "--- gateway inference ---"
for model in "$MODEL_UID" "$SERVED_NAME"; do
  resp=$(curl -sf --max-time "$CURL_MAX" -X POST "$GATEWAY/v1/chat/completions" -H "Content-Type: application/json" \
    -d "{\"model\":\"$model\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"max_tokens\":8}" || true)
  echo "$resp" | grep -q mock && ok "chat model=$model" || bad "chat model=$model: $(echo "$resp" | head -c 120)"
done

comp=$(curl -sf --max-time "$CURL_MAX" -X POST "$GATEWAY/v1/completions" -H "Content-Type: application/json" \
  -d "{\"model\":\"$SERVED_NAME\",\"prompt\":\"hi\",\"max_tokens\":8}" || true)
echo "$comp" | grep -q mock && ok "completions" || bad "completions: $(echo "$comp" | head -c 120)"

echo "--- pre-first-byte retry (issue #42) ---"
# replica 0 accepts and never answers, replica 1 is healthy: the client must see a
# normal 200 stream (retried), not a committed-then-truncated response.
retry_spec=$(cat <<EOF
{"model_uid":"$RETRY_MODEL","model_name":"$SERVED_NAME","model_source":"local","engine_type":"vllm","config":{"served_model_name":"$SERVED_NAME"},"created_at_ms":$TS,"updated_at_ms":$TS}
EOF
)
meta_cmd put "/models/$RETRY_MODEL/spec" "$retry_spec" >/dev/null
for pair in "0:$MOCK_STALL_URL" "1:$MOCK_URL"; do
  rid=${pair%%:*}; base=${pair#*:}
  meta_cmd put "/endpoints/$RETRY_MODEL/$rid" "{\"model_uid\":\"$RETRY_MODEL\",\"replica_id\":$rid,\"plan_version\":1,\"node_id\":\"ci-node\",\"endpoint_kind\":\"native_http\",\"api_flavor\":\"openai\",\"status\":\"ready\",\"last_heartbeat_ms\":$TS,\"base_url\":\"$base\"}" >/dev/null
done
TS2="$(now_ms)"
meta_cmd put "/stats/$RETRY_MODEL/0" "{\"model_uid\":\"$RETRY_MODEL\",\"replica_id\":0,\"last_updated_ms\":$TS2,\"pending_requests\":0}" >/dev/null
meta_cmd put "/stats/$RETRY_MODEL/1" "{\"model_uid\":\"$RETRY_MODEL\",\"replica_id\":1,\"last_updated_ms\":$TS2,\"pending_requests\":5}" >/dev/null
sleep 2
retry_out=$(curl -sN --max-time 20 -X POST "$ROUTER/v1/chat/completions" -H "Content-Type: application/json" \
  -d "{\"model\":\"$RETRY_MODEL\",\"stream\":true,\"max_tokens\":8,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" || true)
# Grep a file, not a pipe: the payload is ~40 KB, so `grep -q` exits on the first
# match, `echo` takes SIGPIPE, and `set -o pipefail` turns a *successful* match into a
# failing pipeline (engineering.md §14).
printf '%s' "$retry_out" > "$ROOT/logs/ci-retry-stream.out"
grep -q 'mock' "$ROOT/logs/ci-retry-stream.out" && ok "stalled-before-first-byte replica retried to a healthy one" \
  || bad "pre-first-byte retry: $(tail -c 120 "$ROOT/logs/ci-retry-stream.out")"
grep -q '\[DONE\]' "$ROOT/logs/ci-retry-stream.out" && ok "retried stream completed with [DONE]" \
  || bad "retried stream did not complete"
curl -s "$ROUTER/metrics" | grep -qE '^nebula_router_first_byte_retry_total [1-9]' \
  && ok "first_byte_retry_total counted the retry" || bad "first_byte_retry_total not incremented"

echo "--- pre-first-byte retry, embedded mode (issue #42) ---"
EMBEDDED_GATEWAY="${EMBEDDED_GATEWAY:-http://127.0.0.1:8082}"
env NEBULA_AUTH_DISABLED=1 NEBULA_ROUTER_MODE=embedded \
    NEBULA_PROXY_FIRST_BYTE_TIMEOUT_MS=1500 NEBULA_PROXY_FIRST_BYTE_TOTAL_BUDGET_MS=8000 \
    NEBULA_PROXY_STREAM_IDLE_TIMEOUT_MS=1500 \
    "$BIN/gateway" \
  --listen-addr 127.0.0.1:8082 \
  --router-url "$EMBEDDED_GATEWAY" \
  --meta-endpoint "$NEBULA_META_ENDPOINT" >"$ROOT/logs/ci-gateway-embedded.log" 2>&1 &
PIDS+=("$!")
sleep 5
if wait_http "$EMBEDDED_GATEWAY/healthz" "embedded gateway" 20; then
  TS3="$(now_ms)"
  meta_cmd put "/stats/$RETRY_MODEL/0" "{\"model_uid\":\"$RETRY_MODEL\",\"replica_id\":0,\"last_updated_ms\":$TS3,\"pending_requests\":0}" >/dev/null
  meta_cmd put "/stats/$RETRY_MODEL/1" "{\"model_uid\":\"$RETRY_MODEL\",\"replica_id\":1,\"last_updated_ms\":$TS3,\"pending_requests\":5}" >/dev/null
  sleep 2
  emb_out=$(curl -sN --max-time 20 -X POST "$EMBEDDED_GATEWAY/v1/chat/completions" -H "Content-Type: application/json" \
    -d "{\"model\":\"$RETRY_MODEL\",\"stream\":true,\"max_tokens\":8,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" || true)
  printf '%s' "$emb_out" > "$ROOT/logs/ci-retry-embedded.out"
  grep -q 'mock' "$ROOT/logs/ci-retry-embedded.out" && ok "embedded: stalled replica retried, client streamed normally" \
    || bad "embedded pre-first-byte retry: $(tail -c 120 "$ROOT/logs/ci-retry-embedded.out")"
  curl -s "$EMBEDDED_GATEWAY/metrics" | grep -qE '^nebula_gateway_first_byte_retry_total [1-9]' \
    && ok "embedded: first_byte_retry_total counted the retry" || bad "embedded: retry counter did not move"
else
  bad "embedded gateway did not start"
fi

echo "--- stalled upstream stream (issue #37) ---"
# The mock sends two frames then never a [DONE]; the router's idle deadline has to end
# the response AND tell the client why. A silent truncation (body ends, no error frame)
# is the failure mode this guards against.
stall_start=$SECONDS
stall_body=$(curl -sN --max-time 15 -X POST "$ROUTER/v1/chat/completions" -H "Content-Type: application/json" \
  -d "{\"model\":\"$SERVED_NAME\",\"stream\":true,\"max_tokens\":8,\"messages\":[{\"role\":\"user\",\"content\":\"__stall__\"}]}" || true)
stall_secs=$((SECONDS - stall_start))
printf '%s' "$stall_body" > "$ROOT/logs/ci-stall-stream.out"
if grep -q '"error"' "$ROOT/logs/ci-stall-stream.out"; then
  ok "stalled stream ends with an error frame"
else
  bad "stalled stream ended without an error frame: $(tail -c 120 "$ROOT/logs/ci-stall-stream.out")"
fi
if grep -q '\[DONE\]' "$ROOT/logs/ci-stall-stream.out"; then
  bad "stalled stream must not claim completion with [DONE]"
else
  ok "stalled stream does not fake [DONE]"
fi
if [ "$stall_secs" -le 10 ]; then
  ok "stalled stream bounded by the idle deadline (${stall_secs}s)"
else
  bad "stalled stream took ${stall_secs}s (idle deadline not applied)"
fi

echo "--- gateway model discovery ---"
curl -fsS --max-time "$CURL_MAX" "$GATEWAY/v1/models" |
  python3 -c 'import json,sys
sys.exit(not any(m["id"] == sys.argv[1] for m in json.load(sys.stdin)["data"]))' "$MODEL_UID" \
  && ok "gateway lists seeded model" || bad "gateway model discovery"

if [ "$RUN_CANCEL_SSE" = "1" ]; then
  echo "--- cancel SSE (router) ---"
  if MODEL="$MODEL_UID" ROUTER_URL="$ROUTER" "$ROOT/scripts/test_cancel_sse.sh"; then
    ok "cancel SSE contract"
  else
    bad "cancel SSE contract"
  fi
fi

echo ""
echo "========== Summary: $pass passed, $fail failed =========="
if [ "$fail" -ne 0 ]; then
  for f in ci-router ci-gateway ci-metad; do
    [ -f "$ROOT/logs/$f.log" ] && echo "--- $f.log ---" && tail -20 "$ROOT/logs/$f.log" || true
  done
fi
[ "$fail" -eq 0 ]
