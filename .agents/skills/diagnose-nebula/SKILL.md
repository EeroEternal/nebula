---
name: diagnose-nebula
description: Strictly read-only observation and troubleshooting for Nebula clusters using `nebula observe`, `nebula node`, `nebula endpoint`, `nebula slo`, `nebula canary`, `nebula capacity`, and `nebula meta`. Never mutates cluster state.
---

# Diagnose Nebula (Strictly Read-Only Triage)

**Rule: Zero mutations.** Never run `put`, `delete`, `load`, `scale`, `stop`, or `drain` under this skill.

## Step 1: Automated Doctor & Capability Probe

```bash
nebula capabilities --json
nebula observe doctor --json
```

## Step 2: Branch by Symptom / Failing Check

- **MetaStore / Raft (`meta.connectivity`, `meta.raft_quorum`)**:
  ```bash
  nebula meta raft-status --json
  ```
- **Scheduler / Placement stuck (`scheduler.leader`)**:
  ```bash
  nebula meta get /nebula/election/scheduler --json
  nebula meta list /deployments/ --values --limit 50 --json
  nebula meta list /placements/ --values --limit 50 --json
  nebula capacity --json
  ```
- **Node / GPU / Disk issues (`nodes.heartbeats`)**:
  ```bash
  nebula node list --json
  nebula node get <node_id> --json
  nebula disk status --json
  ```
- **Endpoint unhealthy / Latency / KV hit-rate drop**:
  ```bash
  nebula endpoint list --json
  nebula observe kv --json
  nebula observe latency --component router --json
  nebula slo eval <model_uid> --json
  nebula observe metrics --component gateway --filter error --json
  nebula audit --limit 30 --json
  ```
- **Flapping state transitions**:
  ```bash
  nebula observe watch --prefix /endpoints/ --limit 20 --json
  ```

## Step 3: Report Evidence & Handoff

Summarize: (1) failing checks, (2) exact observed keys/metrics (`node_id`, `model_uid`, `status_detail`, `p95_ms`, `token_savings_pct`), and (3) recommended next command for `operate-nebula` or `recover-nebula-control-plane`.
