---
name: tune-nebula-kv
description: Observe and tune Nebula KV-cache affinity, prefix-cache routing, pd_split placement, and Tool-Pause L1 pinning within Zone C / S2 boundaries.
---

# Tune Nebula KV & Routing

## 1. Establish Baseline Telemetry

```bash
nebula observe kv --json
nebula observe latency --component router --json
nebula endpoint list --json
```

Capture:
- `kv_prefix.prefix_hit_pct` & `kv_prefix.token_savings_pct`
- `pd_split.warm_lookups`, `short_bypass`, `prefill_spillover`
- `tool_pause.continuation_hits` & `pinned_tokens`
- Per-replica `kv_cache_usage` & `prefix_cache_hit_rate`

## 2. Boundary Checks (Zone C / S2)

- Never modify engine internals or attempt per-request KV byte handoffs.
- Verify all engines and routers share the exact same `NEBULA_KV_HASH_SEED`.
- Verify `HardwarePool` constraints align with `pd_split` roles (`nebula pool list --json`, `nebula capacity --json`).

## 3. Before/After Verification

Any routing or pool change must be compared against the Step 1 baseline using `nebula observe kv --json` and `nebula observe latency --json`.
