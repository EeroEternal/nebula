#!/usr/bin/env bash
# nebula-stack.sh — start / stop / status for the Nebula control plane,
# the MetaStore container, and the k8s-controller-managed model Pod.
#
# Run this on the control-plane host (MetaStore + gateway/router/bff + k8s-controller).
# Defaults match the "xinference" control node; override via env vars as needed.
#
#   ./scripts/nebula-stack.sh status   # show current state (safe, read-only)
#   ./scripts/nebula-stack.sh stop     # drop pod expectation -> delete pod -> stop control plane -> stop MetaStore
#   ./scripts/nebula-stack.sh start    # start MetaStore -> start control plane -> restore pod expectation
#
# Why delete the MetaStore deployment first on stop: k8s-controller reconciles
# `/deployments/{model_uid}` into Pods, so deleting the Pod alone gets recreated.
set -euo pipefail

# ---- config (override with env vars) -----------------------------------------
BIN_DIR="${BIN_DIR:-$HOME/nebula-src/target/release}"
LOG_DIR="${LOG_DIR:-$HOME/nebula-stack-logs}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
META_DATA_DIR="${META_DATA_DIR:-$HOME/nebula-meta-data}"
# Native Rust Nebula KV Cache Manager (optional; used for shared-KV prefix dedup & pd_split)
NEBULA_KV_ENABLED="${NEBULA_KV_ENABLED:-0}"
NEBULA_KV_PORT="${NEBULA_KV_PORT:-9000}"
export NEBULA_KV_MANAGER_URL="${NEBULA_KV_MANAGER_URL:-http://127.0.0.1:${NEBULA_KV_PORT}}"
KV_HASH_SEED="${NEBULA_KV_HASH_SEED:-42}"
NEBULA_META_ENDPOINT="${NEBULA_META_ENDPOINT:-nebula://127.0.0.1:2380}"
GATEWAY_PORT="${GATEWAY_PORT:-8081}"
ROUTER_PORT="${ROUTER_PORT:-18081}"
BFF_PORT="${BFF_PORT:-18090}"
BFF_DATABASE_URL="${BFF_DATABASE_URL:-postgresql://postgres:postgres@10.244.0.140:5432/nebula}"
K8S_NAMESPACE="${K8S_NAMESPACE:-powerllm}"
GPU_NODE="${GPU_NODE:-xgateway}"
MODEL_UID="${MODEL_UID:-qwen2.5-7b-nebula}"
MODEL_POD="${MODEL_POD:-nebula-${MODEL_UID}}"
DEPLOYMENT_JSON="${DEPLOYMENT_JSON:-{\"model_uid\":\"${MODEL_UID}\",\"desired_state\":\"running\",\"replicas\":1,\"version\":1}}"

# ---- helpers -----------------------------------------------------------------
log() { printf '[nebula-stack] %s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }
metad_running() { pgrep -f "$BIN_DIR/metad" >/dev/null 2>&1; }
meta_ctl_() { "$SCRIPT_DIR/meta_ctl.py" --endpoints="$NEBULA_META_ENDPOINT" "$@"; }
proc_running() { pgrep -f "$BIN_DIR/$1" >/dev/null 2>&1; }

ensure_meta_up() {
  if ! metad_running; then
    log "starting metad ($META_DATA_DIR)"
    mkdir -p "$META_DATA_DIR" "$LOG_DIR"
    nohup "$BIN_DIR/metad" --listen 0.0.0.0:2380 --data-dir "$META_DATA_DIR" >"$LOG_DIR/metad.log" 2>&1 &
  fi
  local i
  for i in $(seq 1 30); do
    meta_ctl_ endpoint health >/dev/null 2>&1 && return 0
    sleep 1
  done
  log "WARN: MetaStore did not report healthy within 30s"
  return 1
}

start_one_proc() {
  local p="$1"
  mkdir -p "$LOG_DIR"
  if proc_running "$p"; then
    log "$p already running"
    return 0
  fi
  case "$p" in
    router)
      log "starting router :$ROUTER_PORT"
      nohup "$BIN_DIR/router" --listen-addr "0.0.0.0:$ROUTER_PORT" \
        --meta-endpoint "$NEBULA_META_ENDPOINT" >"$LOG_DIR/router.log" 2>&1 &
      ;;
    gateway)
      log "starting gateway :$GATEWAY_PORT"
      nohup "$BIN_DIR/gateway" --listen-addr "0.0.0.0:$GATEWAY_PORT" \
        --router-url "http://127.0.0.1:$ROUTER_PORT" \
        --meta-endpoint "$NEBULA_META_ENDPOINT" >"$LOG_DIR/gateway.log" 2>&1 &
      ;;
    bff)
      log "starting bff :$BFF_PORT"
      nohup "$BIN_DIR/bff" --listen-addr "0.0.0.0:$BFF_PORT" \
        --meta-endpoint "$NEBULA_META_ENDPOINT" \
        --database-url "$BFF_DATABASE_URL" >"$LOG_DIR/bff.log" 2>&1 &
      ;;
    k8s-controller)
      log "starting k8s-controller (namespace=$K8S_NAMESPACE gpu-node=$GPU_NODE)"
      nohup "$BIN_DIR/k8s-controller" --meta-endpoint "$NEBULA_META_ENDPOINT" \
        --namespace "$K8S_NAMESPACE" --gpu-node "$GPU_NODE" >"$LOG_DIR/k8s-controller.log" 2>&1 &
      ;;
  esac
}

start_procs() {
  start_one_proc router
  sleep 1
  start_one_proc gateway
  start_one_proc bff
  start_one_proc k8s-controller
  sleep 2
}

cmd_status() {
  echo "--- MetaStore (metad) ---"
  pgrep -af "$BIN_DIR/metad" || echo "(not running)"
  echo "--- nebula-kv ---"
  pgrep -af "nebula serve kv" || echo "(not running)"
  echo "--- control plane ---"
  pgrep -af "$BIN_DIR/nebula-" || echo "(none)"
  echo "--- pods ($K8S_NAMESPACE) ---"
  if have kubectl; then
    kubectl get pods -n "$K8S_NAMESPACE" 2>/dev/null | grep -E "NAME|nebula" || echo "(none)"
  else
    echo "(kubectl not available)"
  fi
  echo "--- /deployments/$MODEL_UID ---"
  if metad_running; then
    meta_ctl_ get "/deployments/$MODEL_UID" --print-value-only 2>/dev/null || echo "(unset)"
  else
    echo "(MetaStore stopped)"
  fi
}

# Native Rust Nebula KV Cache Manager (`nebula serve kv`).
# Enabled when NEBULA_KV_ENABLED=1.
ensure_kv_up() {
  if [ "$NEBULA_KV_ENABLED" != "1" ]; then
    log "NEBULA_KV_ENABLED!=1 — skipping nebula serve kv"
    return 0
  fi
  if pgrep -f "nebula serve kv" >/dev/null 2>&1; then
    log "nebula serve kv already running"
    return 0
  fi
  mkdir -p "$LOG_DIR"
  log "starting nebula serve kv on :$NEBULA_KV_PORT"
  nohup "$BIN_DIR/nebula" serve kv --listen "0.0.0.0:${NEBULA_KV_PORT}" \
    >"$LOG_DIR/nebula-kv.log" 2>&1 &
  local i
  for i in $(seq 1 30); do
    if curl -sf --max-time 2 "http://127.0.0.1:${NEBULA_KV_PORT}/healthz" >/dev/null 2>&1; then
      log "nebula serve kv (:$NEBULA_KV_PORT) ready"
      return 0
    fi
    sleep 1
  done
  log "ERROR: nebula serve kv did not become ready within 30s"
  return 1
}

cmd_start() {
  ensure_meta_up
  ensure_kv_up
  start_procs
  local existing=""
  existing="$(meta_ctl_ get "/deployments/$MODEL_UID" --print-value-only 2>/dev/null || true)"
  if [ -n "$existing" ] && [ "${FORCE_DEPLOYMENT_RESET:-0}" != "1" ]; then
    log "preserving existing deployment expectation /deployments/$MODEL_UID (set FORCE_DEPLOYMENT_RESET=1 to overwrite)"
  else
    log "seeding default deployment expectation /deployments/$MODEL_UID"
    meta_ctl_ put "/deployments/$MODEL_UID" "$DEPLOYMENT_JSON" >/dev/null
  fi
  log "done — k8s-controller will reconcile pod(s) for $MODEL_UID"
  cmd_status
}

# Rolling control-plane binary restart: restarts each binary one at a time,
# waiting for the old process to release its listening port before starting the
# new binary, while keeping MetaStore, /deployments/$MODEL_UID, nebula-kv,
# and running engine Pods untouched.
cmd_restart_control_plane() {
  ensure_meta_up
  local p i failed=0
  for p in router gateway bff k8s-controller; do
    if proc_running "$p"; then
      log "stopping $p for binary upgrade"
      pkill -f "$BIN_DIR/$p" || true
      for i in $(seq 1 20); do
        proc_running "$p" || break
        sleep 0.5
      done
      if proc_running "$p"; then
        log "WARN: $p did not exit within 10s; sending SIGKILL"
        pkill -9 -f "$BIN_DIR/$p" || true
        sleep 0.5
      fi
    fi
    start_one_proc "$p"
    sleep 1
    if ! proc_running "$p"; then
      log "ERROR: $p failed to stay running after restart"
      failed=1
    fi
  done
  cmd_status
  if [ "$failed" -ne 0 ]; then
    log "ERROR: one or more control-plane binaries failed to restart"
    return 1
  fi
  log "control plane restarted (deployments and engine pods untouched)"
}

cmd_stop() {
  # 1) drop desired state first so the controller does not recreate the pod
  if ensure_meta_up; then
    log "deleting deployment expectation /deployments/$MODEL_UID"
    meta_ctl_ del "/deployments/$MODEL_UID" >/dev/null || true
  fi
  # 2) delete all replica pods (label selector) + the legacy single pod name
  if have kubectl; then
    log "deleting model pods $K8S_NAMESPACE (label nebula.model_uid=$MODEL_UID)"
    kubectl delete pod -n "$K8S_NAMESPACE" "$MODEL_POD" --ignore-not-found --wait=false >/dev/null 2>&1 || true
    kubectl delete pod -n "$K8S_NAMESPACE" -l "nebula.model_uid=$MODEL_UID" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  # 2b) stop nebula serve kv if running
  if pgrep -f "nebula serve kv" >/dev/null 2>&1; then
    log "stopping nebula serve kv"
    pkill -f "nebula serve kv" || true
  fi

  # 3) stop the control plane
  local p
  for p in k8s-controller bff gateway router; do
    if proc_running "$p"; then
      log "stopping $p"
      pkill -f "$BIN_DIR/$p" || true
    fi
  done
  sleep 2
  # 4) stop metad
  if metad_running; then
    log "stopping metad"
    pkill -f "$BIN_DIR/metad" || true
  fi
  cmd_status
}

case "${1:-status}" in
  start) cmd_start ;;
  restart-control-plane) cmd_restart_control_plane ;;
  stop) cmd_stop ;;
  status) cmd_status ;;
  *)
    echo "usage: $0 {start|restart-control-plane|stop|status}"
    exit 1
    ;;
esac
