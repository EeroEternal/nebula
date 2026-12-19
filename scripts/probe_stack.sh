#!/usr/bin/env bash
# Probe Nebula stack: MetaStore endpoints, node stats, engine alerts, Docker containers, GPU.
set -euo pipefail

META_ENDPOINT="${NEBULA_META_ENDPOINT:-nebula://127.0.0.1:2380}"
NODE_METRICS="${NODE_METRICS:-http://127.0.0.1:9090/metrics}"
MODEL_UID="${MODEL_UID:-}"
META_CTL="${META_CTL:-$(cd "$(dirname "$0")" && pwd)/meta_ctl.py}"

echo "=== MetaStore endpoints ==="
"$META_CTL" --endpoints="$META_ENDPOINT" get --prefix /endpoints/ --keys-only 2>/dev/null || true
"$META_CTL" --endpoints="$META_ENDPOINT" get --prefix /endpoints/ 2>/dev/null | head -80 || true

echo ""
echo "=== engine probe alerts (/alerts/) ==="
"$META_CTL" --endpoints="$META_ENDPOINT" get --prefix /alerts/ 2>/dev/null | tail -40 || true

echo ""
echo "=== node metrics (probe / GPU) ==="
curl -sf "$NODE_METRICS" 2>/dev/null | grep -E 'nebula_node_engine_(probe_failures|container_running|kv_cache_usage|pending_requests)' || echo "(node metrics unreachable)"

echo ""
echo "=== Docker engine containers ==="
docker ps -a --filter 'name=nebula-' --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}' 2>/dev/null || true

if [[ -n "$MODEL_UID" ]]; then
  cname="nebula-${MODEL_UID//[^a-zA-Z0-9_]/_}-0"
  echo ""
  echo "=== inspect $cname ==="
  docker inspect -f 'Running={{.State.Running}} OOMKilled={{.State.OOMKilled}} ExitCode={{.State.ExitCode}} Status={{.State.Status}}' "$cname" 2>/dev/null || echo "(container not found)"
fi

echo ""
echo "=== GPU (nvidia-smi) ==="
nvidia-smi --query-gpu=index,name,memory.used,memory.total,utilization.gpu,temperature.gpu --format=csv,noheader 2>/dev/null || echo "(no GPU)"

# --- Nebula KV Cache Manager (optional) ---------------------------------------
NEBULA_KV_HTTP="${NEBULA_KV_MANAGER_URL:-http://127.0.0.1:9000}"
if curl -sf --max-time 2 "$NEBULA_KV_HTTP/healthz" >/dev/null 2>&1; then
  echo "nebula-kv: reachable ($NEBULA_KV_HTTP/healthz)"
else
  echo "nebula-kv: not reachable (optional unless kv_sharing is enabled)"
fi
