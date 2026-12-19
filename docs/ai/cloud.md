# Cloud / local environment bridge

Non-obvious runtime notes. Canonical setup: [`docs/dev/setup.md`](../dev/setup.md), [`README.md`](../../README.md). Do not duplicate those docs here.

- **Rust:** pinned to 1.92 by `rust-toolchain.toml` (UniGateway MSRV). `cargo build --workspace --release` before `bin/nebula-up.sh` (it runs `target/release/` binaries).
- **MetaStore:** built-in `metad` binary is built from `cargo build --workspace`; `bin/nebula-up.sh` starts `target/release/metad` directly.
- **Stack:** copy `deploy/nebula.env.example` → `deploy/nebula.env` (gitignored); `OBSERVE_AUTH_MODE=internal`. Ports: gateway 8081, router 18081, MetaStore 2380.
- **Gateway auth:** `NEBULA_AUTH_TOKENS=dev-token:admin` (`token:role` or `token:role:tenant_id`) + `Authorization: Bearer …`, or `NEBULA_AUTH_DISABLED=1`. Multi-tenant: `NEBULA_MULTI_TENANT=1` + MetaStore `/tenants/{id}`.
- **No GPU in cloud VMs:** real `nebula-node` + vLLM is excluded from `docker-compose.yml`. Mock an OpenAI endpoint at MetaStore `/endpoints/{model_uid}/{replica_id}` (`status: "ready"`, reachable `base_url`).
