#!/bin/bash
set -e

# Paths (adjust these if running on a different machine)
NEBULA_ROOT=$(cd "$(dirname "$0")/.." && pwd)
LOG_DIR="$NEBULA_ROOT/logs"
ENV_FILE="${NEBULA_ENV_FILE:-$NEBULA_ROOT/deploy/nebula.env}"

# Load centralized environment config when present.
if [ -f "$ENV_FILE" ]; then
    set -a
    . "$ENV_FILE"
    set +a
fi

# Configuration
ETCD_ENDPOINT="${ETCD_ENDPOINT:-http://127.0.0.1:2379}"
GATEWAY_PORT="${GATEWAY_PORT:-8081}"
ROUTER_PORT="${ROUTER_PORT:-18081}"
NODE_PORT="${NODE_PORT:-10824}"
MODEL_UID="${MODEL_UID:-qwen2_5_0_5b}"
MODEL_NAME="${MODEL_NAME:-Qwen/Qwen2.5-0.5B-Instruct}"
NODE_ID="${NODE_ID:-node_gpu0}"
VLLM_IMAGE="${VLLM_IMAGE:-vllm/vllm-openai:v0.11.0}"
VLLM_MODEL_DIR="${VLLM_MODEL_DIR:-/DATA/Model}"
SEED_DEPLOYMENT="${SEED_DEPLOYMENT:-0}"
NEBULA_AUTH_DISABLED="${NEBULA_AUTH_DISABLED:-0}"

# xtrace config for observability/audit APIs.
# OBSERVE_TOKEN is the bearer token used when Nebula calls xtrace.
# Example: export OBSERVE_TOKEN="nebula-xtrace-token-2026"
OBSERVE_URL="${OBSERVE_URL:-http://127.0.0.1:8742}"
OBSERVE_TOKEN="${OBSERVE_TOKEN:-}"
OBSERVE_AUTH_MODE="${OBSERVE_AUTH_MODE:-internal}"

mkdir -p "$LOG_DIR"

echo "Starting Nebula Service Stack..."
echo "Logs will be written to $LOG_DIR"
echo "env file: $ENV_FILE"
echo "xtrace url: $OBSERVE_URL"
echo "xtrace auth mode: $OBSERVE_AUTH_MODE"
if [ -z "$OBSERVE_TOKEN" ]; then
    echo "xtrace token: (empty)"
else
    echo "xtrace token: (configured)"
fi

# 1. Start Etcd
if pgrep -x "etcd" > /dev/null; then
    echo "Etcd is already running."
else
    echo "Starting Etcd..."
    ETCD_DATA_DIR="/tmp/nebula-etcd"
    mkdir -p "$ETCD_DATA_DIR"
    nohup ~/bin/etcd --data-dir "$ETCD_DATA_DIR" --advertise-client-urls http://0.0.0.0:2379 --listen-client-urls http://0.0.0.0:2379 > "$LOG_DIR/etcd.log" 2>&1 &
    sleep 2
fi

# 2. Start Router
echo "Starting Nebula Router..."
if [ "$NEBULA_AUTH_DISABLED" = "1" ]; then
	nohup env NEBULA_AUTH_DISABLED=1 "$NEBULA_ROOT/target/release/router" \
		--listen-addr "0.0.0.0:$ROUTER_PORT" \
		--etcd-endpoint "$ETCD_ENDPOINT" > "$LOG_DIR/router.log" 2>&1 &
else
	nohup "$NEBULA_ROOT/target/release/router" \
		--listen-addr "0.0.0.0:$ROUTER_PORT" \
		--etcd-endpoint "$ETCD_ENDPOINT" > "$LOG_DIR/router.log" 2>&1 &
fi

# 2.5 Start Scheduler
echo "Starting Nebula Scheduler..."
nohup "$NEBULA_ROOT/target/release/scheduler" \
    --etcd-endpoint "$ETCD_ENDPOINT" \
    --default-node-id "$NODE_ID" \
    --default-port "$NODE_PORT" > "$LOG_DIR/scheduler.log" 2>&1 &

# 3. Start Gateway
if [ "$NEBULA_AUTH_DISABLED" = "1" ]; then
	nohup env NEBULA_AUTH_DISABLED=1 "$NEBULA_ROOT/target/release/gateway" \
		--listen-addr "0.0.0.0:$GATEWAY_PORT" \
		--router-url "http://127.0.0.1:$ROUTER_PORT" \
		--xtrace-url "$OBSERVE_URL" \
		--xtrace-token "$OBSERVE_TOKEN" > "$LOG_DIR/gateway.log" 2>&1 &
else
	nohup "$NEBULA_ROOT/target/release/gateway" \
		--listen-addr "0.0.0.0:$GATEWAY_PORT" \
		--router-url "http://127.0.0.1:$ROUTER_PORT" \
		--xtrace-url "$OBSERVE_URL" \
		--xtrace-token "$OBSERVE_TOKEN" > "$LOG_DIR/gateway.log" 2>&1 &
fi

# 4. Start Node (docker mode — all vLLM runs inside containers)
echo "Starting Nebula Node ($NODE_ID) [docker: $VLLM_IMAGE]..."
nohup "$NEBULA_ROOT/target/release/node" \
    --node-id "$NODE_ID" \
    --etcd-endpoint "$ETCD_ENDPOINT" \
    --vllm-docker-image "$VLLM_IMAGE" \
    --vllm-model-dir "$VLLM_MODEL_DIR" \
    --vllm-port "$NODE_PORT" \
    --vllm-use-modelscope \
    --ready-timeout-secs 3600 > "$LOG_DIR/node_$NODE_ID.log" 2>&1 &

if [ "$SEED_DEPLOYMENT" = "1" ]; then
	echo "Seeding model spec + deployment for $MODEL_UID..."
	MODEL_UID="$MODEL_UID" MODEL_NAME="$MODEL_NAME" \
		"$NEBULA_ROOT/scripts/seed_deployment.sh" || \
		echo "WARN: seed_deployment.sh failed (is etcdctl installed?)"
fi

echo "All services started!"
echo "Gateway: http://127.0.0.1:$GATEWAY_PORT"
echo "Router:  http://127.0.0.1:$ROUTER_PORT"
echo "Node:    $NODE_ID (Model: $MODEL_NAME)"
