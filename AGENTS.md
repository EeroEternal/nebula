# AGENTS.md — Code Agent Collaboration Specification

Lightweight entry for AI coding agents. Nebula is a **CLI-first, headless** inference orchestration platform (`nebula` CLI, crates under `crates/`). Details live in [`docs/ai/agents/`](docs/ai/agents/) and `.agents/skills/`; **do NOT load all chapters by default**.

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
| Bootstrap cluster / `nebula serve meta` / pools | skill [`deploy-nebula-cluster`](.agents/skills/deploy-nebula-cluster/SKILL.md), [`docs/dev/metad.md`](docs/dev/metad.md) |
| Day-2 model ops / `apply` / `scale` / `drain` | skill [`operate-nebula`](.agents/skills/operate-nebula/SKILL.md), [`docs/manual/cli.md`](docs/manual/cli.md) |
| Read-only observe / triage / troubleshoot | skill [`diagnose-nebula`](.agents/skills/diagnose-nebula/SKILL.md), [`docs/manual/observability.md`](docs/manual/observability.md) |
| KV affinity / `pd_split` / prefix tuning | skill [`tune-nebula-kv`](.agents/skills/tune-nebula-kv/SKILL.md), [`docs/dev/kv-governance.md`](docs/dev/kv-governance.md) |
| Break-glass Raft / MetaStore recovery | skill [`recover-nebula-control-plane`](.agents/skills/recover-nebula-control-plane/SKILL.md) |
| `git stash` / design docs | skills `git-stash-safe`, `verify-design-doc` |
| Release / PR review / local CI push | skills `release`, `review`, `pre-push-local-gates` |
| MetaStore / HA / K8s / engineering / commits | [`docs/dev/metad.md`](docs/dev/metad.md), [`docs/arch/ha.md`](docs/arch/ha.md), [`docs/dev/k8s.md`](docs/dev/k8s.md), [`engineering.md`](docs/ai/agents/engineering.md), [`commit-style.md`](docs/ai/agents/commit-style.md) |

## Always Active

1. **No Piggybacking**: Commits/PRs must not carry unrelated changes; split via `git reset --mixed HEAD~1`.
2. **Zero Hallucination Code**: Every definition has callers; caches have a store policy; metrics track success and failure; TODOs reference issues. Docs never cite skeleton-only features.
3. **Safe Stash**: Honest names; `git diff --stat` before stash; `cargo check --tests` after pop; never stash lockfiles or build scripts.
4. **Release Guardrail**: No merge to main and no release tags without explicit human approval.
5. **CLI-First & Headless**: No Web UI (`frontend/` removed). All ops use `nebula` CLI (`--json`, `--dry-run`, `--wait`, deterministic exit codes `0..5`) and HTTP/OpenAI APIs.
6. **MetaStore is control-plane authority**: 准入三问; one write owner; Gateway/Router hot path reads `/endpoints/` via reactive snapshot only. Pluggable via `crates/meta` (`nebula serve meta` WAL/Raft or etcd).
7. **K8s is execution plane only**: do not replace MetaStore with the kube API; no dual-reconcile of Node vs controller.
8. **Local CI only**: Never add or revive GitHub Actions test workflows. Push gate is `./scripts/ci.sh`.
9. **Plugin/middleware** for custom data-plane logic. Never hardcode tenant branches into the core pipeline.
10. **Docs layout**: `manual/` `versions/` `dev/` `arch/`; sole index `docs/README.md`; short names; `manual/` has no roadmap checkboxes.
11. **Native Rust KV Cache (`crates/kv`)**: `nebula serve kv` owns L1 DRAM / L2 NVMe KV chunk storage, cross-replica prefix dedup (`zstep`/`vllm`/`sglang`), lookup/pin/unpin/clear, and shared `NEBULA_KV_HASH_SEED`; no LMCache dependency.
12. **HA first**: Design for active-active; local state must be rebuildable; leases/quotas require shared ownership, TTL, epoch/fencing, and idempotent transitions.

## Skills Index

Authoritative skills: `.agents/skills/`.

- **Nebula Ops**: `deploy-nebula-cluster` · `operate-nebula` · `diagnose-nebula` · `tune-nebula-kv` · `recover-nebula-control-plane`
- **Repo / Dev**: `git-stash-safe` · `promote-lesson` · `verify-design-doc` · `pre-push-local-gates` · `release` · `review` · `api-key-lifecycle-security`
