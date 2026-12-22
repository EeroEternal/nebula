# Nebula

**Headless, CLI-first, zero-PostgreSQL, zero-external-database** LLM inference orchestration platform written in Rust.

Nebula orchestrates black-box inference engines (**vLLM**, **SGLang**, **XEngine**, **TokenSpeed**) from a single GPU workstation (`nebula up`) to 1,000–10,000+ GPU clusters (`nebula serve meta` Raft HA + Watch Fan-out Proxy + KV-aware routing & `pd_split`).

---

For an externally managed XEngine, see [XEngine deployment](docs/dev/xengine.md).
Use `nebula up --xengine-url http://xengine:8000 --xengine-model chat` on a private network with gateway authentication configured.

## Quickstart (Zero External Dependencies)

```bash
# Build the single unified CLI binary (embeds MetaStore, Scheduler, Router, Gateway, and MCP Server)
cargo build --bin nebula

# Start an all-in-one single-binary local stack (zero sibling binaries, no external database, zero Postgres)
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
| `crates/meta` (`metad`) | Pluggable `MetaStore`: in-memory, CRC32 WAL+Snapshot, 3-node OpenRaft HA with ephemeral telemetry fast-path (`/stats/`, `/download_progress/`), Prefix Router, and Watch Fan-out Cache Proxy |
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

## Integrating Nebula + Engine Images into Serving Platforms & Apps

External serving platforms, API gateways, and applications interact with Nebula **exclusively through Gateway (`:8081`)** — do not expose Router (`:18081`) or MetaStore (`:2380`) directly.

```text
App / SDK / Serving Platform
  ├─ Inference (Data Plane):  POST http://<nebula>:8081/v1/chat/completions  (OpenAI)
  │                           POST http://<nebula>:8081/v1/messages          (Anthropic)
  ├─ Lifecycle (Control Plane): /platform/v1/*  (load/scale/stop/status)
  └─ Probes & Metrics:        GET  /healthz, GET /metrics
        │
        ▼
  Nebula Container (`nebula:local`, Gateway + Router + MetaStore)
        │  KV-prefix routing / session affinity / optional `nebula serve kv`
        ▼
  Engine Container Image (XEngine `xe-server` / vLLM / SGLang / TokenSpeed)
```

### 1. Build the Nebula Container Image

```bash
# Produces a minimal single-binary image (deploy/Dockerfile, exposes :8081)
./scripts/build_cli_image.sh nebula:local
```

### 2. Wrap an Engine Container Image (Sidecar / Compose Pattern)

Use this pattern when your platform (Docker Compose, Podman, Kubernetes Pod, Nomad, etc.) already launches an inference engine container image and you want Nebula to wrap it with OpenAI/Anthropic gateway auth, health/metrics scraping, and KV-aware routing:

```yaml
services:
  xengine:
    image: <your-xengine-image>:<tag>
    command:
      - xe-server
      - serve
      - --model-dir
      - /models/my-model
      - --served-model-name
      - Qwen3.8-Flash-Next-w8a8-mtp
      - --host
      - 0.0.0.0
      - --port
      - "8000"
    volumes:
      - /data/models:/models:ro

  nebula:
    image: nebula:local
    environment:
      NEBULA_AUTH_TOKENS: "${NEBULA_TOKEN}:operator"
    command:
      - up
      - --xengine-url
      - http://xengine:8000
      - --xengine-model
      - Qwen3.8-Flash-Next-w8a8-mtp
    ports:
      - "8081:8081"
    depends_on:
      - xengine
```

- Served model names containing dots or mixed case (e.g. `Qwen3.8-Flash-Next-w8a8-mtp`) are automatically normalized to a DNS-safe `model_uid` internally while preserving the original model name on `/v1/models` and `/v1/chat/completions`.
- For private local testing only, `--auth-disabled` can replace `NEBULA_AUTH_TOKENS`. Never disable auth on shared networks.

### 3. Let Nebula Manage Engine Images Across GPU/NPU Hosts (Node Pattern)

When Nebula manages multi-replica engine containers (multi-GPU/NPU DP, KV-prefix routing, or `pd_split`), run `nebula serve node` on each accelerator host and point it at your engine image and model directory:

```bash
nebula serve node \
  --node-id gpu-node-01 \
  --meta-endpoint nebula://<metad-host>:2380 \
  --xengine-docker-image <your-xengine-image>:<tag> \
  --xengine-bin "xe-server serve" \
  --xengine-model-dir /data/models
```

- For multi-replica shared L1 DRAM / L2 NVMe KV cache and `pd_split`, run `nebula serve kv` alongside the control plane (see [`docs/dev/nebula-kv-connector.md`](docs/dev/nebula-kv-connector.md) and [`docs/dev/engines.md`](docs/dev/engines.md)).
- Converge deployments declaratively via `nebula apply -f cluster.yaml --wait`, or programmatically via Gateway Control Plane APIs (`POST /platform/v1/models/load`, OpenAPI spec in [`docs/dev/openapi-control.yaml`](docs/dev/openapi-control.yaml)).

### 4. Connect Applications & Upstream Platforms

- **OpenAI-compatible apps / SDKs / gateways** (LiteLLM, OpenWebUI, LangChain, Dify, custom services):
  ```bash
  curl http://<nebula-host>:8081/v1/chat/completions \
    -H "Authorization: Bearer ${NEBULA_TOKEN}" \
    -H "Content-Type: application/json" \
    -d '{"model":"Qwen3.8-Flash-Next-w8a8-mtp","messages":[{"role":"user","content":"Hello"}]}'
  ```
- **Anthropic-compatible clients**: point base URL to `http://<nebula-host>:8081` (`/v1/messages`).
- **Platform control plane & observability**:
  - Auth roles via `NEBULA_AUTH_TOKENS="<token>:<viewer|operator|admin>[:<tenant_id>]"` (verify with `GET /platform/v1/whoami`).
  - Liveness probe: `GET /healthz`; Prometheus metrics: `GET /metrics`.
- **Detailed integration guides**:
  - Upper-layer platform contract: [`docs/dev/integration.md`](docs/dev/integration.md)
  - XEngine attachment & cluster hosting: [`docs/dev/xengine.md`](docs/dev/xengine.md)
  - Multi-engine (vLLM / SGLang) & PD disaggregation: [`docs/dev/engines.md`](docs/dev/engines.md)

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
