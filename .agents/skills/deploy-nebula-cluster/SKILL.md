---
name: deploy-nebula-cluster
description: Bootstrap and configure a headless Nebula cluster (Day-0/Day-1): `nebula serve meta` (WAL/Raft/Watch Proxy), scheduler/router/gateway/node topology, and HardwarePools. Do NOT use for Day-2 model ops or incident triage.
---

# Deploy Nebula Cluster (Day-0 / Day-1)

## 1. Choose MetaStore Topology

- **Single-node durable WAL (dev / edge / small cluster)**:
  ```bash
  nebula serve meta --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta
  ```
- **3-node HA Raft cluster**:
  ```bash
  PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
  nebula serve meta --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1
  ```
- **Large-scale Watch Fan-out Proxy (1,000–10,000+ GPUs)**:
  ```bash
  nebula serve meta --listen 0.0.0.0:2380 \
    --proxy-upstream "nebula://m1:2381,nebula://m2:2382,nebula://m3:2383"
  ```

## 2. Configure Hardware Pools & Verify Readiness

```bash
export NEBULA_META_ENDPOINT="nebula://m1:2381,nebula://m2:2382,nebula://m3:2383"
nebula meta raft-status --json
nebula pool create prod-gpu --platform nvidia-cuda --nodes gpu-01 --nodes gpu-02 --json
nebula capabilities --json
nebula observe doctor --json
```

## 3. Acceptance Gate

Cluster bootstrap is only complete when:
1. `nebula meta raft-status --json` shows quorum reachable and a single `current_leader` (in Raft mode).
2. `nebula observe doctor --json` exits `0` with `scheduler.leader = pass` and `nodes.heartbeats = pass`.
