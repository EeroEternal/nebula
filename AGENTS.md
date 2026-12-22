# AGENTS.md — Code Agent Collaboration Specification

Lightweight entry for AI coding agents. Nebula v3 is a **slim, CLI-first, XEngine-only** inference wrapper & control plane (`nebula` CLI, 8 crates under `crates/`). Details live in [`docs/ai/agents/`](docs/ai/agents/) and `.agents/skills/`; **do NOT load all chapters by default**.

## Knowledge Tiering & Token Budget

| Tier | Content | Entry |
| --- | --- | --- |
| **Standing Constraints** | Inviolable rules | This file; expanded in [`docs/ai/agents/`](docs/ai/agents/) |
| **Reusable Workflows** | Procedures & gate commands | `.agents/skills/*/SKILL.md` |
| **Vendor/Env Bridges** | Toolchain / cloud VM | [`docs/dev/setup.md`](docs/dev/setup.md), [`docs/ai/cloud.md`](docs/ai/cloud.md) |
| **Domain Specs** | CLI / XEngine / API contract | [`docs/dev/xengine.md`](docs/dev/xengine.md), [`docs/dev/openapi-control.yaml`](docs/dev/openapi-control.yaml), [`docs/manual/cli.md`](docs/manual/cli.md) |

Hard limit **80 lines**, machine-checked by [`scripts/check_agents_budget.sh`](scripts/check_agents_budget.sh) in `./scripts/ci.sh`. Near the limit: **zero-sum** (add one, remove one). Do not promote one-off mistakes; use skill [`promote-lesson`](.agents/skills/promote-lesson/SKILL.md) after ≥ 2 sessions.

## Agent Reading Map

| Task Signal | Required Reading |
| --- | --- |
| XEngine attachment / node launch | [`docs/dev/xengine.md`](docs/dev/xengine.md), [`docs/dev/integration.md`](docs/dev/integration.md) |
| Day-2 model ops / `apply` / `scale` / `drain` | skill [`operate-nebula`](.agents/skills/operate-nebula/SKILL.md), [`docs/manual/cli.md`](docs/manual/cli.md) |
| Read-only observe / triage / troubleshoot | skill [`diagnose-nebula`](.agents/skills/diagnose-nebula/SKILL.md), [`docs/manual/observability.md`](docs/manual/observability.md) |
| `git stash` / design docs | skills `git-stash-safe`, `verify-design-doc` |
| Release / PR review / local CI push | skills `release`, `review`, `pre-push-local-gates` |
| Engineering / commits | [`engineering.md`](docs/ai/agents/engineering.md), [`commit-style.md`](docs/ai/agents/commit-style.md) |

## Always Active

1. **XEngine-Only Scope (v3)**: Nebula wraps and manages **XEngine (`xe-server serve`)** exclusively. Do not re-introduce vLLM/SGLang/TokenSpeed adapters, K8s controllers, Raft MetaStore, distributed KV server (`crates/kv`), or PD disaggregation.
2. **Preserve `/platform/v1/*` Contract**: Keep Gateway `/platform/v1/*` routes and [`docs/dev/openapi-control.yaml`](docs/dev/openapi-control.yaml) backward-compatible for upper-layer platforms.
3. **No Piggybacking**: Commits/PRs must not carry unrelated changes; split via `git reset --mixed HEAD~1`.
4. **Zero Hallucination Code**: Every definition has callers; metrics track success and failure; docs never cite removed or skeleton-only features.
5. **Safe Stash**: Honest names; `git diff --stat` before stash; `cargo check --tests` after pop; never stash lockfiles or build scripts.
6. **Release Guardrail**: No merge to main and no release tags without explicit human approval.
7. **CLI-First & Headless**: No Web UI. All ops use `nebula` CLI (`--json`, `--dry-run`, `--wait`, exit codes `0..5`) and Gateway HTTP APIs (`/v1/*`, `/platform/v1/*`).
8. **Lightweight MetaStore (`crates/meta`)**: Single-node in-memory or CRC32 WAL (`nebula serve meta`) is the control-plane authority; Gateway/Router hot path reads `/endpoints/` via reactive snapshot only.
9. **Local CI only**: Never add or revive GitHub Actions test workflows. Push gate is `./scripts/ci.sh`.
10. **Docs layout**: `manual/` `versions/` `dev/` `arch/`; sole index `docs/README.md`; short names; `manual/` has no roadmap checkboxes.
