---
name: operate-nebula
description: Day-2 headless Nebula model and traffic operations via `nebula` CLI: capacity checks, declarative `apply`, load/scale/stop, drain, and inference smoke tests. Do NOT use for broken clusters (use `diagnose-nebula`).
---

# Operate Nebula (Day-2 Model & Traffic Runbook)

Always pass `--json` (`-o json`). Rely on deterministic exit codes: `0=ok`, `1=error`, `2=unhealthy/SLO breach`, `3=not_found`, `4=conflict`, `5=wait_timeout`.

## 1. Pre-Flight Check

```bash
nebula observe doctor --json
nebula capacity --json
```

If `doctor` exits `2`, stop and switch to `diagnose-nebula`.

## 2. Deploy / Scale / Stop Models (Zero-BFF)

- **Declarative manifest (preferred for reproducible ops)**:
  ```bash
  nebula apply -f model.json --dry-run --json
  nebula apply -f model.json --wait --timeout 180 --idempotency-key "<uuid>" --json
  ```
- **Imperative load / scale / stop**:
  ```bash
  nebula model load --name "Qwen/Qwen2.5-7B-Instruct" --uid qwen-7b --replicas 1 --dry-run --json
  nebula model load --name "Qwen/Qwen2.5-7B-Instruct" --uid qwen-7b --replicas 1 --wait --timeout 180 --json
  nebula model scale qwen-7b --replicas 2 --wait --timeout 180 --json
  nebula model stop qwen-7b --dry-run --json
  ```

## 3. Verify Inference & Graceful Maintenance

```bash
nebula endpoint list --model qwen-7b --json
nebula chat -m qwen-7b --message "Reply with OK" --max-tokens 16
nebula drain --node-id gpu-01 --dry-run --json
nebula drain --node-id gpu-01 --json
```

## 4. Safety Guardrails

- Preview destructive mutations (`stop`, `drain`, `pool delete`) with `--dry-run --json` first.
- Never stop a GPU host before draining it with `nebula drain --node-id <id>`.
- Never mutate raw MetaStore keys via `nebula meta put/delete` during normal operations.
