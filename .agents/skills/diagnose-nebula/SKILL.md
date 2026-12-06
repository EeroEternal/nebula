---
name: diagnose-nebula
description: Observe and troubleshoot a Nebula cluster using `nebula observe`, `nebula node`, `nebula endpoint`, and `nebula meta`. Use when a cluster is unhealthy, models fail to schedule/start, inference latency spikes, or Raft/MetaStore fails over.
---

# Diagnose Nebula (Agent Troubleshooting Runbook)

Follow this structured top-down triage procedure using `--json` outputs so every conclusion is backed by observed evidence.

## Step 1: Run Automated Doctor

```bash
nebula observe doctor --json
```

- Exit code `0`: no `fail` checks; inspect any `warn` items.
- Exit code `2`: one or more `fail` checks. Branch immediately based on the failing `check` name:

## Step 2: Branch by Failing Check

### A. `meta.connectivity` or `meta.raft_quorum` Failed
```bash
nebula meta raft-status --json
```
- Verify at least `(N/2)+1` peers have `reachable: true` and agree on a single `current_leader`.
- If a node is unreachable, inspect its `nebula-metad` process/disk; do **not** wipe its `--data-dir` while the cluster still holds quorum unless replacing a dead disk.

### B. `scheduler.leader` Warning / Missing
```bash
nebula meta get /nebula/election/scheduler --json
```
- Check if `expires_at_ms` is in the past or the key is missing.
- Verify `nebula-scheduler` is running and pointing to the same `NEBULA_META_ENDPOINT`.

### C. `nodes.heartbeats` Stale or 0 Nodes
```bash
nebula node list --json
nebula node get <node_id> --json
```
- Check `last_heartbeat_ms`, per-GPU `memory_used_mb / memory_total_mb`, `temperature_c`, and `disk.usage_pct`.
- If heartbeats are stale, check `nebula-node` process and lease keepalive logs.

### D. `endpoints.health` Failed (`Unhealthy` / `Failed`)
```bash
nebula endpoint list --json
```
- Inspect `status`, `status_detail` (e.g. OOM, engine exit code), `node_id`, `waiting_requests`, and `kv_cache_usage`.
- Compare desired vs placed state:
  ```bash
  nebula meta list /deployments/ --values --json
  nebula meta list /placements/ --values --json
  ```

### E. High Latency, Queueing, or 5xx on Data Plane
```bash
nebula observe metrics --component router --filter kv --json
nebula observe metrics --component gateway --filter error --json
nebula logs --lines 200
```
- Check `waiting_requests` and `kv_cache_usage` in `nebula endpoint list --json`.
- Watch live control-plane transitions if flapping is suspected:
  ```bash
  nebula observe watch --prefix /endpoints/ --limit 20 --json
  ```

## Step 3: Report Evidence

Always summarize:
1. Exact failing check(s) from `nebula observe doctor --json`.
2. Root cause backed by specific keys/metrics (`node_id`, `model_uid`, `status_detail`, `current_leader`).
3. Concrete remediation command(s) and post-fix verification result.
