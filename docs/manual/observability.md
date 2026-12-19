# Nebula 观测与排障指南

Nebula 采用无头 CLI + 结构化遥测的观测体系，所有观测与排障均通过 `nebula` CLI 直接获取（表格或 `--json`），同时兼容 Prometheus 与 OTLP/xtrace。

---

## 1. 四层观测信号

| 观测层 | 数据来源 | CLI 入口 |
| --- | --- | --- |
| **控制面协调态** | MetaStore（`nebula serve meta` / MetaStore）：`/nodes/`、`/endpoints/`、`/deployments/`、`/placements/`、`/nebula/election/` | `nebula observe overview`、`nebula capacity`、`nebula meta list`、`nebula observe watch` |
| **共识与存储健康** | `metad` `/v1/raft/metrics` & `/healthz` | `nebula meta raft-status`、`nebula observe doctor` |
| **引擎实时遥测** | `/stats/`（`running_requests`、`waiting_requests`、`kv_cache_usage`、`prefix_cache_hit_rate`）与 `/nodes/*/status`（GPU 显存/利用率/温度） | `nebula top`、`nebula node list/get`、`nebula endpoint list`、`nebula disk status` |
| **数据面指标、KV 与治理** | Gateway/Router/Scheduler/Node `/metrics` & `/healthz`、`/platform/v1/{slo,canaries,audit-logs,operations}` | `nebula observe kv`、`nebula observe latency`、`nebula observe metrics`、`nebula slo eval`、`nebula canary list`、`nebula audit` |

---

## 2. 核心观测命令

### 2.1 一键诊断（`nebula observe doctor`）
```bash
nebula observe doctor --json
nebula observe doctor --meta-only --json
```
检查维度：
1. `meta.connectivity`：MetaStore 连通性与快照读。
2. `meta.raft_quorum`：多节点 Raft 法定人数与唯一 Leader。
3. `scheduler.leader`：`/nebula/election/scheduler` 租约有效。
4. `nodes.heartbeats`：注册节点心跳延迟（≤ 30s）。
5. `endpoints.health`：是否存在 `Unhealthy` / `Failed` 端点。
6. `scheduler.healthz` / `router.healthz` / `gateway.healthz` 与 `gateway.quota_view`（`nebula_gateway_quota_view_fresh`）。

任一关键项 `fail` 时返回退出码 `2`。

### 2.2 KV 亲和、PD-Split 与 Tool-Pause 专项观测
```bash
nebula observe kv --json
```
聚合 Router 指标与 `/stats/`，直接给出：
- 前缀缓存命中率（`prefix_hit_pct`）与节省的 Prefill Token 比例（`token_savings_pct`）
- `pd_split` 命中、短请求旁路与 Prefill 溢出计数
- 编程 Agent `tool_pause` 标记、续写命中与 L1 Pin Token 数
- 熔断器打开/跳过与陈旧统计丢弃计数

### 2.3 分位延迟（TTFT / TPOT / E2E）与多组件指标
```bash
nebula observe latency --component router --json
nebula observe metrics --component all --filter error --json
nebula observe metrics --component nodes --json
```

### 2.4 实时终端面板与变更流
```bash
nebula top --interval 2
nebula observe watch --prefix /endpoints/ --json | jq '{rev: .revision, event, key}'
```

---

## 3. 故障排障决策树

1. **控制面超时 / 写失败**：执行 `nebula meta raft-status --json`，核查多数派与 Leader；若为单节点 WAL，检查进程与磁盘空间。
2. **模型提交后未就绪**：依次执行 `nebula observe doctor --json`、`nebula capacity --json`、`nebula meta list /placements/ --values --json` 定位是否显存不足或调度器未选主。
3. **推理延迟升高或 5xx 增加**：执行 `nebula observe latency --json`、`nebula observe kv --json`、`nebula endpoint list --json`（看 `waiting_requests`、`kv_cache_usage`、`status_detail`）以及 `nebula slo eval <uid> --json`。
4. **节点维护或异常摘流**：执行 `nebula drain --node-id <node_id> --dry-run --json` 预检后再执行优雅排空。
