---
name: recover-nebula-control-plane
description: Break-glass recovery for Nebula control plane (Raft peer replacement, stuck `/placements/` cleanup, stale lease recovery). Requires explicit human approval before any write.
---

# Recover Nebula Control Plane (Break-Glass)

**Hard Guardrail:** Obtain explicit human approval before executing ANY `nebula meta put` or `nebula meta delete`.

## 1. Capture Pre-Change Snapshot (Mandatory)

```bash
nebula meta raft-status --json
nebula meta list /placements/ --values --json > /tmp/nebula-placements-backup.json
nebula meta list /deployments/ --values --json > /tmp/nebula-deployments-backup.json
```

## 2. Safe Mutation Rules

- Never wipe a Raft peer's `--data-dir` while the cluster still holds quorum unless replacing a failed disk.
- Always preview raw MetaStore writes with `--dry-run --json` and fence with `--expected-revision <rev>` (CAS) so concurrent controller writes are never clobbered:
  ```bash
  nebula meta get <key> --json
  nebula meta put <key> '<json>' --expected-revision <rev> --dry-run --json
  nebula meta put <key> '<json>' --expected-revision <rev> --json
  ```
- After recovery, verify convergence with `nebula observe doctor --json`.
