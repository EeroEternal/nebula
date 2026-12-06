# AGENTS.md — Code Agent Collaboration Specification

Lightweight entry for AI coding agents. Nebula is a **CLI-first, headless** inference orchestration platform. Details live in [`docs/ai/agents/`](docs/ai/agents/) and `.agents/skills/`; **do NOT load all chapters by default**.

## Knowledge Tiering & Token Budget

| Tier | Content | Entry |
| --- | --- | --- |
| **Standing Constraints** | Inviolable rules | This file; expanded in [`docs/ai/agents/`](docs/ai/agents/) |
| **Reusable Workflows** | Procedures & gate commands | `.agents/skills/*/SKILL.md` |
| **Vendor/Env Bridges** | Toolchain / cloud VM | [`docs/dev/setup.md`](docs/dev/setup.md), [`docs/ai/cloud.md`](docs/ai/cloud.md) |
| **Domain Specs** | CLI / architecture / meta | [`docs/manual/cli.md`](docs/manual/cli.md), [`docs/arch/architecture.md`](docs/arch/architecture.md), [`docs/dev/metad.md`](docs/dev/metad.md) |

Hard limit **80 lines**, machine-checked by [`scripts/check_agents_budget.sh`](scripts/check_agents_budget.sh) in `./scripts/ci.sh`. Near the limit: **zero-sum** (add one, remove one). Do not promote one-off mistakes; use skill [`promote-lesson`](.agents/skills/promote-lesson/SKILL.md) after ≥ 2 sessions.

## Agent Reading Map

| Task Signal | Required Reading |
| --- | --- |
| Operate cluster / deploy / scale / drain via CLI | skill [`operate-nebula`](.agents/skills/operate-nebula/SKILL.md), [`docs/manual/cli.md`](docs/manual/cli.md) |
| Observe / diagnose / troubleshoot cluster | skill [`diagnose-nebula`](.agents/skills/diagnose-nebula/SKILL.md), [`docs/manual/observability.md`](docs/manual/observability.md) |
| `git stash` | skill [`git-stash-safe`](.agents/skills/git-stash-safe/SKILL.md) |
| SQL / BFF schema | skill [`add-sql-migration`](.agents/skills/add-sql-migration/SKILL.md) |
| Design docs / DDL / Mermaid | skill [`verify-design-doc`](.agents/skills/verify-design-doc/SKILL.md) |
| Release / tagging | skill [`release`](.agents/skills/release/SKILL.md) |
| Code review / PR audit | skill [`review`](.agents/skills/review/SKILL.md) |
| MetaStore / etcd / `nebula-metad` / Raft | [`docs/dev/metad.md`](docs/dev/metad.md), [`docs/dev/etcd.md`](docs/dev/etcd.md), [`docs/dev/ownership.md`](docs/dev/ownership.md) |
| HA / multi-instance / lease / quota / failover | [`docs/arch/ha.md`](docs/arch/ha.md), [`docs/dev/metad.md`](docs/dev/metad.md) |
| K8s runtime | [`docs/dev/k8s.md`](docs/dev/k8s.md) |
| KV affinity / `pd_split` / KV governance | [`docs/dev/direction.md`](docs/dev/direction.md), [`docs/arch/pool.md`](docs/arch/pool.md), [`docs/dev/kv-governance.md`](docs/dev/kv-governance.md) |
| Docs under `docs/` | [`docs-layout.md`](docs/ai/agents/docs-layout.md) |
| `tokio::spawn` / scripts / exit codes | [`engineering.md`](docs/ai/agents/engineering.md) |
| Commit messages | [`commit-style.md`](docs/ai/agents/commit-style.md) |
| Push / local CI | skill [`pre-push-local-gates`](.agents/skills/pre-push-local-gates/SKILL.md) |

## Always Active

1. **No Piggybacking**: Commits/PRs must not carry unrelated changes; split via `git reset --mixed HEAD~1`.
2. **Zero Hallucination Code**: Every definition has callers; caches have a store policy; metrics track success and failure; TODOs reference issues. Docs never cite skeleton-only features.
3. **Safe Stash**: Honest names; `git diff --stat` before stash; `cargo check --tests` after pop; never stash lockfiles or build scripts.
4. **Release Guardrail**: No merge to main and no release tags without explicit human approval.
5. **CLI-First & Headless**: Nebula ships no Web UI (`frontend/` removed). All user/agent operations go through `nebula` CLI (supporting `--output json` and deterministic exit codes) and HTTP/OpenAI APIs.
6. **MetaStore is the control-plane authority**: 准入三问; one write owner; Gateway/Router hot path reads `/endpoints/` via reactive snapshot only. Pluggable via `nebula-meta` (`nebula-metad` WAL/Raft or etcd). See [`docs/dev/metad.md`](docs/dev/metad.md).
7. **K8s is execution plane only**: do not replace MetaStore with the kube API; no dual-reconcile of Node vs controller. See [`docs/dev/k8s.md`](docs/dev/k8s.md).
8. **Local CI only**: Never add or revive GitHub Actions test workflows. Push gate is `./scripts/ci.sh`.
9. **Plugin/middleware** for custom data-plane logic (headers, auth decoration, masking). Never hardcode tenant branches into the core pipeline.
10. **Docs layout**: `manual/` `versions/` `dev/` `arch/`; sole index `docs/README.md`; short names; `manual/` has no roadmap checkboxes.
11. **Zone C / S2**: Nebula orchestrates above engine black-boxes; never touch engine internals, pass KV bytes, or do per-request handoffs. Treat KV as a tiered resource (**declare / isolate / warm / account**), aligned only by deploy-time constraints, the shared `NEBULA_KV_HASH_SEED` invariant, and hint-only recomputable state.
12. **HA first**: Design for active-active from the first version; local state must be rebuildable. Leases/quotas/sessions require shared ownership, TTL, epoch/fencing, and idempotent transitions. No single-Gateway/Owner assumption; production acceptance includes multi-instance fault injection. See [`docs/arch/ha.md`](docs/arch/ha.md).

## Skills Index

Authoritative skills: `.agents/skills/`.

- [`operate-nebula`](.agents/skills/operate-nebula/SKILL.md) · [`diagnose-nebula`](.agents/skills/diagnose-nebula/SKILL.md)
- [`git-stash-safe`](.agents/skills/git-stash-safe/SKILL.md) · [`add-sql-migration`](.agents/skills/add-sql-migration/SKILL.md) · [`promote-lesson`](.agents/skills/promote-lesson/SKILL.md)
- [`verify-design-doc`](.agents/skills/verify-design-doc/SKILL.md) · [`pre-push-local-gates`](.agents/skills/pre-push-local-gates/SKILL.md)
- [`release`](.agents/skills/release/SKILL.md) · [`review`](.agents/skills/review/SKILL.md) · [`api-key-lifecycle-security`](.agents/skills/api-key-lifecycle-security/SKILL.md)
