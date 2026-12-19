# MetaStore 放什么 / 不放什么

> 控制面元数据边界（2026-07-13）。Keyspace 总表见 [`../arch/architecture.md`](../arch/architecture.md)；`/stats/` 字段见 [`stats.md`](./stats.md)。抽象：`nebula-meta::MetaStore`。Agent 硬规则见仓库根 [`AGENTS.md`](../../AGENTS.md)。

MetaStore 是 **声明式协调层的唯一权威**，不是通用数据库。本地缓存可丢可重建；对账是「MetaStore vs runtime」清孤儿。K8s 仅作引擎执行面时的边界见 [`k8s.md`](./k8s.md)。**Agent / 开发硬约束**见仓库根 [`AGENTS.md`](../../AGENTS.md)「MetaStore 使用约束规范」。

## 准入准则

写入须同时满足：多组件共享（list/watch/CAS）、需要协调语义（watch / lease / CAS / 选主）、体量小且只要最新值。缺一 → 默认不进（Postgres / Prometheus / xtrace / Loki / 本地盘）。

**生命周期：** 节点附属、随进程消失的 key **必须**挂 Node 共享 lease（或短 TTL）；声明类配置无 lease。

## A. 应进（协调真相）

| Key 前缀 | 写者 | 消费者 | 生命周期 |
|----------|------|--------|----------|
| `/models/…/spec`、`/deployments/` | BFF（主） | Scheduler | 持久；Deployment 唯一期望写入口 |
| `/placements/` | Scheduler（CAS） | Node、Router | 持久；`plan_version` |
| `/endpoints/`、`/stats/`、`/capabilities/` | Node | Router、Scheduler、BFF | **lease** |
| `/nodes/…/status` | Node | Scheduler、BFF | **lease** |
| `/images/` | BFF（主） | Node watch、Scheduler | 持久镜像注册 |
| `/image_status/` | Node | BFF | **lease** |
| `/compat/`、`/slos/`、`/canaries/` | BFF | Scheduler / 发布路径 | 持久治理 |
| `/tenants/` | BFF | Gateway（可选准入） | 持久小配置 |
| `/model_gc_requests/` | BFF | Node | 工作队列；**带 TTL**，Node 处理后删 |
| `/operations/` | Gateway | Gateway（集成方 poll） | **短 TTL**（~24h）；异步部署/扩缩/停止追踪 |
| `/idempotency/` | Gateway | Gateway | **短 TTL**（~24h）；Control POST 幂等键 |
| `/nebula/election/…` | Scheduler | Scheduler | lease + CAS fencing |
| `/autotune/permits/{uuid}` | BFF | 多 BFF 及 MetaStore CAS 事务 | **短 TTL** 写许可；原子拒绝迟到/已撤销意图，不存实验历史 |

`/stats/` 只含实时控制字段，历史观测不进 MetaStore（见 [`stats.md`](./stats.md)）。

## B. 节点运维附属（应进，非热路径）

| Key 前缀 | 说明 | 生命周期 |
|----------|------|----------|
| `/model_cache/` | 节点本地模型缓存清单 | **lease**；Node 扫描刷新 |
| `/node_disk/` | 节点磁盘占用快照 | **lease** |
| `/download_progress/` | 下载进度 | 短 TTL（~30s） |
| `/alerts/{node}/disk_*` | 磁盘告警位 | **lease**；趋势告警走 Prometheus |

## C. 已迁入 Postgres（BFF 专用资产与历史）

以下前缀已从 MetaStore 完全迁入 PostgreSQL（`bff_*` 表），Scheduler/Node/Gateway 热路径不碰 PG：
- `/templates/` → `bff_templates`
- `/pricing/` → `bff_pricing`
- `/usage/{tenant}/{window}` → `bff_usage`
- `/benchmarks/runs|profiles/...` → `bff_benchmark_runs`, `bff_benchmark_profiles`
- `/model_profiles/` → `bff_model_profiles`
- `/model_requests/` → 遗留兼容已收敛，禁止新写。

## D. 不应进

控制台账号/SSO/会话 → Postgres。Trace → xtrace。时序/告警曲线 → Prometheus。日志 → Loki。模型权重/镜像层 → 本地盘/仓库。审计全文/token 明文 → 审计与密钥系统。高基数 `tenant_id` → 禁止进 Prometheus label。

## 新增 key

先过准入准则与 [`ownership.md`](./ownership.md) 唯一写入口，再改本文件与 `architecture.md` Keyspace。只有 BFF 自读写 → 默认 Postgres，勿开新 MetaStore 前缀。

## 拟议（尚未实现）

| Key 前缀 | 预期写者 | 说明 |
|----------|----------|------|
| （无） | | |

> `/pools/{pool_id}`（L2 HardwarePool，BFF 写、Scheduler 读）**已实现 CRUD**（`nebula-control/src/pool.rs`，v1.8.0 L2 池化）；放置侧硬过滤按 [`../arch/pool.md`](../arch/pool.md) P2a 推进。
