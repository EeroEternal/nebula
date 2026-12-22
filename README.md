# Nebula v3

**Slim, headless, CLI-first Rust wrapper & control plane for [XEngine](../XEngine).**

Nebula v3 focuses strictly on wrapping and managing **XEngine (`xe-server serve`)** replicas with:
- **OpenAI & Anthropic Gateway (`/v1/chat/completions`, `/v1/responses`, `/v1/messages`, `/v1/models`)** with Bearer auth, rate/quota admission, audit logging, and Prometheus `/metrics`.
- **Stable Platform Control API (`/platform/v1/*`)** (contract in [`docs/dev/openapi-control.yaml`](docs/dev/openapi-control.yaml)) for upper-layer platforms (`models/load`, `deployment`, `scale`, `stop`, `replicas`, `nodes`, `operations`, `health/summary`, `cluster/status`, `pools`, `webhooks`, `whoami`, `drain`).
- **Lightweight Embedded/Standalone Router**: health/circuit-breaker, pre-first-byte retry, least-pending / P2C / session-affinity / lightweight prefix-affinity routing (zero tokenizer/ZMQ overhead).
- **XEngine Node Lifecycle Manager (`nebula serve node`)**: launches, reuses, monitors, drains, and scrapes `xengine:*` Prometheus metrics for local binary or Docker XEngine replicas.
- **Zero-External-Database State (`crates/meta`)**: embedded in-memory or CRC32 WAL persistence (no Postgres, no etcd, no Raft).

---

## Quickstart

```bash
# Build the unified CLI binary (embeds MetaStore, Scheduler, Router, Gateway)
cargo build --bin nebula

# Mode 1: Wrap an externally managed XEngine instance (sidecar / Compose pattern)
export NEBULA_AUTH_TOKENS="${NEBULA_TOKEN}:operator"
./target/debug/nebula up \
  --xengine-url http://127.0.0.1:43537 \
  --xengine-model Qwen3.8-Flash-Next-w8a8-mtp

# Mode 2: Local control plane + managed XEngine node(s)
./target/debug/nebula up --data-dir /tmp/nebula-meta --auth-disabled
# On each GPU/NPU host:
cargo build --bin node
./target/debug/nebula serve node \
  --node-id gpu-node-01 \
  --meta-endpoint nebula://127.0.0.1:2380 \
  --xengine-bin "xe-server serve" \
  --xengine-model-dir /data/models

# Declarative deploy & inspect
./target/debug/nebula plan -f cluster.yaml
./target/debug/nebula apply -f cluster.yaml --wait
./target/debug/nebula observe doctor --json
./target/debug/nebula observe overview --json
```

---

## Workspace Layout (v3 — 8 Crates)

| Crate | Role |
| --- | --- |
| `crates/cli` (`nebula`) | Single-binary unified CLI (`nebula up`, `nebula serve meta\|scheduler\|router\|gateway\|node`, `plan`, `apply`, `model`, `node`, `endpoint`, `observe`, `capacity`) |
| `crates/gateway` | OpenAI (`/v1/*`) & Anthropic (`/v1/messages`) data plane + `/platform/v1/*` control API + embedded router |
| `crates/router` | Lightweight XEngine replica router (circuit breaker, pre-first-byte retry, least-pending / P2C / session & prefix affinity) |
| `crates/node` | XEngine host execution agent (local process / Docker lifecycle, GPU telemetry, `/metrics` scraping, graceful drain) |
| `crates/scheduler` | Leader-elected `/deployments/` → `/placements/` reconciler with CAS fencing |
| `crates/control` | Shared `/platform/v1/*` control-plane services (models, deployments, operations, pools, inventory) |
| `crates/meta` (`metad`) | Lightweight `MetaStore`: in-memory & CRC32 WAL+Snapshot with HTTP/SSE API |
| `crates/common` | Shared XEngine domain types, CLI flag encoder, `xengine:*` metrics parser, auth, admission & transport |

Removed in v3 (slimmed down for XEngine-only focus): `crates/kv`, `crates/k8s-controller`, `crates/observe`, vLLM/SGLang/TokenSpeed adapters, Raft/Watch-Proxy MetaStore, PD disaggregation, ZMQ/tokenizer prefix engine, Tool-Pause, Autotune/Selection/ShadowShape, and MCP server.

---

## Local CI Gate

```bash
./scripts/ci.sh
```
