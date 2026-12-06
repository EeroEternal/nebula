# Nebula 观测与排障指南

Nebula 采用无头 CLI + 结构化遥测的观测体系，所有观测数据均可通过 `nebula observe`、`nebula node`、`nebula endpoint`、`nebula meta` 直接以表格或 JSON 格式获取，同时无缝对接 Prometheus 与 OTLP/xtrace。

---

## 1. 四层观测信号

| 观测层 | 数据来源 | CLI 入口 |
| --- | --- | --- |
| **控制面协调态** | MetaStore（`nebula-metad` / etcd）：`/nodes/`、`/endpoints/`、`/deployments/`、`/placements/`、`/nebula/election/` | `nebula observe overview`、`nebula meta list`、`nebula observe watch` |
| **共识与存储健康** | `nebula-metad` `/v1/raft/metrics` & `/healthz` | `nebula meta raft-status`、`nebula observe doctor` |
| **引擎实时遥测** | Node 周期性采集并上报的 `/stats/`（`running_requests`、`waiting_requests`、`kv_cache_usage`、`prefix_cache_hit_rate`）与 `/nodes/*/status`（GPU 显存/利用率/温度） | `nebula node list/get`、`nebula endpoint list` |
| **数据面指标与日志** | Gateway `/metrics` `/healthz` `/logs`、Router `/metrics` `/healthz`、OTLP Trace | `nebula observe metrics`、`nebula logs` |

---

## 2. 日常巡检命令

### 2.1 一键诊断（Doctor）

```bash
nebula observe doctor --json
```

检查清单：
1. `meta.connectivity`：MetaStore 连通性与快照读是否正常。
2. `meta.raft_quorum`：当使用多节点 `nebula://` 时，验证在线节点数是否达到多数派且存在唯一 Leader。
3. `scheduler.leader`：验证 `/nebula/election/scheduler` 租约有效且未过期。
4. `nodes.heartbeats`：检查是否存在注册节点且心跳时间距今 ≤ 30 秒。
5. `endpoints.health`：检查是否存在 `Unhealthy` 或 `Failed` 状态的推理端点。
6. `router.healthz` / `gateway.healthz`：探测数据面入口存活。

当任何关键项为 `fail` 时，命令以退出码 `2` 退出，并附带 `hint` 排障提示。

### 2.2 集群实时总览（Overview）

```bash
nebula observe overview
```

聚合输出：
- MetaStore 端点与 Raft 节点状态
- Scheduler 当前 Leader 与 Epoch
- 节点数、总 GPU 数、已用/总显存（MB）
- Deployment 数量与 Endpoint 状态分布（`ready` / `starting` / `unhealthy` / `draining` / `failed`）
- Gateway / Router 存活状态

### 2.3 指标过滤与分析（Metrics）

```bash
# 查看 Router KV 前缀缓存命中率与路由指标
nebula observe metrics --component router --filter kv --json

# 查看 Gateway 延迟、排队或错误计数
nebula observe metrics --component gateway --filter error --json
nebula observe metrics --component gateway --filter queue --json
```

### 2.4 实时变更流（Watch）

```bash
# 持续观察端点上下线与状态变化（NDJSON 流，可接 jq 过滤）
nebula observe watch --prefix /endpoints/ --json | jq '{rev: .revision, event, key}'

# 采样最近 5 条调度放置事件后自动退出
nebula observe watch --prefix /placements/ --limit 5 --json
```

---

## 3. 常见故障排障决策树

1. **所有控制面命令超时或报错**：
   - 执行 `nebula meta raft-status --json`，确认多数派节点 `reachable=true` 且有唯一 `current_leader`。
   - 若单机 WAL 模式，检查 `nebula-metad` 进程与 `--data-dir` 磁盘空间。
2. **模型提交后一直不启动 / 无 Endpoint**：
   - 执行 `nebula observe doctor --json` 确认 `scheduler.leader` 为 `pass` 且存在健康 GPU 节点。
   - 执行 `nebula meta list /deployments/ --values` 与 `nebula meta list /placements/ --values` 检查是否生成放置计划。
   - 执行 `nebula node list` 检查可用显存是否满足模型需求。
3. **推理延迟升高或 5xx 增加**：
   - 执行 `nebula endpoint list --json` 查看 `waiting_requests`、`kv_cache_usage` 与 `status_detail`。
   - 执行 `nebula observe metrics --component router --filter kv --json` 检查前缀缓存命中率是否骤降。
   - 执行 `nebula logs --lines 200` 查看 Gateway 上游错误详情。
4. **节点异常下线或需要维护**：
   - 维护前执行 `nebula drain --node-id <node_id>` 优雅排空流量，再停机。
