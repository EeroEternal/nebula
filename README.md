# Nebula

**Headless, CLI-first, zero-PostgreSQL, zero-etcd-required** LLM inference orchestration platform written in Rust.

Nebula orchestrates black-box inference engines (**vLLM**, **SGLang**, **XEngine**, **TokenSpeed**) from a single GPU workstation (`nebula up`) to 1,000–10,000+ GPU clusters (`nebula serve meta` Raft HA + Watch Fan-out Proxy + KV-aware routing & `pd_split`).

---

For an externally managed XEngine, see [XEngine deployment](docs/dev/xengine.md).
Use `nebula up --xengine-url http://xengine:8000 --xengine-model chat` on a private network with gateway authentication configured.

## Quickstart (Zero External Dependencies)

```bash
# Build the single unified CLI binary (embeds MetaStore, Scheduler, Router, Gateway, and MCP Server)
cargo build --bin nebula

# Start an all-in-one single-binary local stack (zero sibling binaries, zero etcd, zero Postgres)
./target/debug/nebula up --data-dir /tmp/nebula-meta --auth-disabled

# Connect Claude / Cursor / Antigravity / OpenClaw directly via built-in MCP Server (stdio)
./target/debug/nebula serve mcp

# GitOps declarative preview & idempotent convergence (YAML or JSON)
./target/debug/nebula plan -f cluster.yaml
./target/debug/nebula apply -f cluster.yaml --wait

# Inspect health, capacity, and capabilities from another terminal
export NEBULA_META_ENDPOINT="nebula://127.0.0.1:2380"
export NEBULA_GATEWAY_URL="http://127.0.0.1:8081"
export NEBULA_SCHEDULER_URL="http://127.0.0.1:8082"

nebula observe doctor --json
nebula capabilities --json
nebula capacity --json
nebula top
```

---

## Architecture & Workspace Layout

All 10 crates live under `crates/` with zero PostgreSQL and zero Web UI dependencies:

| Crate | Role |
| --- | --- |
| `crates/cli` (`nebula`) | Single-binary unified CLI (`nebula up`, `nebula serve meta\|scheduler\|router\|gateway\|mcp\|node`, `plan`, `apply`, `observe`, `top`, `benchmark`, `context`, `completions`) |
| `crates/meta` (`metad`) | Pluggable `MetaStore`: in-memory, CRC32 WAL+Snapshot, 3-node OpenRaft HA with ephemeral telemetry fast-path (`/stats/`, `/download_progress/`), Prefix Router, Watch Fan-out Cache Proxy, and optional etcd compatibility |
| `crates/common` | Shared domain types: placement, endpoints, pools, KV governance, SLOs, admission, quota sharding, auth, telemetry |
| `crates/control` | Shared control-plane services (models, deployments, operations, pools, Nebula KV client, SLO/canary evaluation) |
| `crates/kv` | Native Rust KV Cache Manager (`nebula serve kv`: L1 DRAM / L2 NVMe storage, cross-replica prefix dedup, lookup/pin/unpin/clear) |
| `crates/gateway` | OpenAI (`/v1/*`) & Anthropic (`/v1/messages`) data plane + `/platform/v1/*` control API + MetaStore-backed API keys & webhooks + optional embedded router |
| `crates/router` | KV-prefix & session-affinity routing, `pd_split`, Tool-Pause L1 pinning, circuit breaker, P2C + cold-start ramp |
| `crates/scheduler` | Leader-elected `/deployments/` → `/placements/` reconciler with CAS fencing and pool/platform filtering |
| `crates/node` | GPU host execution agent (engine lifecycle, GPU/disk/cache telemetry, shared lease keepalive) |
| `crates/k8s-controller` | Optional Kubernetes execution plane (one pod per replica) |
| `crates/observe` | Standalone xtrace/OTLP server launcher |

---

## Scaling Topologies

1. **Single host / dev**: `nebula up --data-dir /var/lib/nebula/meta`
2. **Small–medium HA cluster (3–5 nodes)**:
   ```bash
   PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
   nebula serve meta --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1
   ```
3. **1,000–10,000+ GPU cluster**: Add stateless Watch Fan-out Proxy tiers (`nebula serve meta --proxy-upstream nebula://m1:2381,...`) and hot/cold prefix routing (`--route /stats/=...`).

---

## Documentation & Agent Skills

- **Features Overview (v2.1)**: [`docs/manual/features.md`](docs/manual/features.md)
- **User Cases & Walkthroughs**: [`docs/manual/use-cases.md`](docs/manual/use-cases.md)
- **CLI Manual**: [`docs/manual/cli.md`](docs/manual/cli.md)
- **Observability & Troubleshooting**: [`docs/manual/observability.md`](docs/manual/observability.md)
- **Pluggable MetaStore & Raft HA**: [`docs/dev/metad.md`](docs/dev/metad.md)
- **Nebula KV Connector Spec (`xengine`/multi-engine)**: [`docs/dev/nebula-kv-connector.md`](docs/dev/nebula-kv-connector.md)
- **Deployment Guide**: [`docs/manual/deployment.md`](docs/manual/deployment.md)
- **Full Documentation Index**: [`docs/README.md`](docs/README.md)
- **AI Agent Skills**: `.agents/skills/{deploy-nebula-cluster,operate-nebula,diagnose-nebula,tune-nebula-kv,recover-nebula-control-plane}/SKILL.md`

---

## Local CI Gate

Nebula runs all CI locally (no GitHub Actions test workflows):

```bash
./scripts/ci.sh
```
