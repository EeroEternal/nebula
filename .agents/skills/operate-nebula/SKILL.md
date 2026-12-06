---
name: operate-nebula
description: Operate a headless Nebula inference cluster via the `nebula` CLI and `nebula-metad`. Use when starting MetaStore/cluster services, deploying/scaling/stopping/draining models, managing hardware pools, or running inference smoke tests.
---

# Operate Nebula (Agent Runbook)

Nebula is a **CLI-first, headless** inference orchestration platform (no Web UI). Always prefer `--json` (`--output json`) for deterministic machine-readable parsing.

## 1. Environment Discovery

Before mutating cluster state, verify target endpoints and health:

```bash
nebula observe doctor --json
nebula observe overview --json
```

Required environment variables (or equivalent CLI flags):
- `NEBULA_META_ENDPOINT` (`nebula://host:2380`, comma-separated for Raft HA, `local:///path`, or `etcd://host:2379`)
- `NEBULA_GATEWAY_URL` (default `http://127.0.0.1:8081`)
- `NEBULA_ROUTER_URL` (default `http://127.0.0.1:8080`)
- `NEBULA_GATEWAY_TOKEN` (when Gateway auth is enabled)

## 2. Starting Control-Plane MetaStore (`nebula-metad`)

- **Single-node durable WAL (dev / edge / small cluster)**:
  ```bash
  nebula-metad --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta
  ```
- **3-node HA Raft cluster**:
  ```bash
  PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
  nebula-metad --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1
  ```
- **Large-scale Watch Fan-out Proxy (1,000–10,000+ GPUs)**:
  ```bash
  nebula-metad --listen 0.0.0.0:2380 --proxy-upstream "nebula://m1:2381,nebula://m2:2382,nebula://m3:2383"
  ```

## 3. Model Lifecycle Operations

1. **Check available GPU capacity first**:
   ```bash
   nebula node list --json
   ```
2. **Deploy / load a model**:
   ```bash
   nebula model load --name "<hf-or-local-model>" --uid "<model_uid>" --replicas 1
   ```
   (Or via v2 API if BFF is deployed: `nebula model create --name ... --uid ... --engine vllm --start --replicas 1`.)
3. **Wait for readiness** (inspect endpoint transitions):
   ```bash
   nebula endpoint list --model "<model_uid>" --json
   ```
4. **Scale replicas**:
   ```bash
   nebula scale --id "<model_uid>" --replicas 2
   ```
5. **Verify inference end-to-end**:
   ```bash
   nebula chat -m "<model_uid>" --message "Reply with OK" --max-tokens 16
   ```
6. **Graceful drain before maintenance or removal**:
   ```bash
   nebula drain --model-uid "<model_uid>" --replica-id 0
   # or drain an entire GPU host:
   nebula drain --node-id "<node_id>"
   ```

## 4. Safety Guardrails for Agents

- **Always run `nebula observe doctor --json` before and after** any destructive or scaling change.
- **Never delete `/deployments/` or `/placements/` keys directly via `nebula meta delete`** unless explicitly recovering from a stuck state after draining endpoints.
- **Never kill a running GPU node** without draining it first via `nebula drain --node-id <id>`.
- If `nebula observe doctor --json` exits with code `2`, switch to the `diagnose-nebula` skill before taking further action.
