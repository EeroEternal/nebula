# Nebula CLI 使用手册

Nebula 是纯无头（Headless）、CLI-First 的推理编排平台。所有集群部署、扩缩容、排空、控制面检查与观测能力均通过 `nebula` CLI 完成，并原生提供 `--json`（`--output json`）结构化输出与确定性退出码，便于人类运维、脚本与 AI Agent 直接调用。

---

## 1. 全局参数与环境变量

| 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--meta-endpoint`（别名 `--etcd-endpoint`） | `NEBULA_META_ENDPOINT`（兼容 `ETCD_ENDPOINT`） | `http://127.0.0.1:2379` | 控制面 MetaStore 地址，支持 `nebula://`、`etcd://`、`local://`、`memory://`，多节点用逗号分隔 |
| `--gateway-url` | `NEBULA_GATEWAY_URL` | `http://127.0.0.1:8081` | Gateway HTTP 入口 |
| `--router-url` | `NEBULA_ROUTER_URL` | `http://127.0.0.1:8080` | Router HTTP 入口（健康与指标观测） |
| `--bff-url` | `NEBULA_BFF_URL` | `http://127.0.0.1:18090` | 可选 BFF 控制面 API 地址 |
| `--token` | `NEBULA_GATEWAY_TOKEN` | 无 | `Authorization: Bearer` 令牌 |
| `-o, --output <table\|json>` | — | `table` | 全局输出格式 |
| `--json` | — | `false` | `--output json` 的快捷开关 |

### 推荐环境配置示例

```bash
export NEBULA_META_ENDPOINT="nebula://127.0.0.1:2380"
export NEBULA_GATEWAY_URL="http://127.0.0.1:8081"
export NEBULA_ROUTER_URL="http://127.0.0.1:8080"
export NEBULA_GATEWAY_TOKEN="your-admin-token"
```

---

## 2. 观测与诊断（`nebula observe`）

详见 [`observability.md`](./observability.md)。

```bash
# 一站式集群总览（节点、GPU、显存、模型、端点、Scheduler 选主、Raft 状态、组件健康）
nebula observe overview
nebula observe overview --json

# 自动健康诊断（检查 6 大维度；出现 FAIL 时返回退出码 2）
nebula observe doctor
nebula observe doctor --json

# 拉取并结构化过滤 Gateway / Router Prometheus 指标
nebula observe metrics --component router --filter kv --json
nebula observe metrics --component gateway --filter 5xx

# 实时流式监听 MetaStore 变更（--json 输出逐行 NDJSON）
nebula observe watch --prefix /endpoints/
nebula observe watch --prefix /nodes/ --limit 10 --json
```

---

## 3. 节点与端点直连观测（`nebula node` / `nebula endpoint`）

直接读取 MetaStore，不依赖 BFF 或数据库：

```bash
# 查看所有注册 GPU 节点、总显存/已用显存、平均 GPU 利用率、心跳延迟
nebula node list
nebula node list --json

# 查看单节点每张 GPU 型号、显存、利用率、温度、宿主机内存与磁盘占用
nebula node get gpu-node-01 --json

# 查看所有活跃推理端点，并自动关联 /stats/ 实时遥测（运行/排队数、KV 占用、前缀命中率）
nebula endpoint list
nebula endpoint list --model qwen-7b --json
```

---

## 4. 控制面存储与 Raft 管理（`nebula meta`）

```bash
# 查看多节点 nebula-metad Raft 共识状态（角色、Term、Leader、Applied Log Index）
nebula meta raft-status
nebula meta raft-status --json

# 列出指定前缀下的所有控制面 Key
nebula meta list /deployments/
nebula meta list /endpoints/ --values --json

# 读写与删除单个 Key（常用于排障或应急治理）
nebula meta get /nebula/election/scheduler --json
nebula meta put /tenants/demo '{"enabled":true}' --ttl-ms 60000
nebula meta delete /tenants/demo
```

---

## 5. 模型与集群操作（`model` / `scale` / `drain` / `pool` / `chat`）

```bash
# 模型生命周期（v2 / Platform API）
nebula model list --json
nebula model get <model_uid> --json
nebula model create --name "Qwen/Qwen2.5-7B-Instruct" --uid qwen-7b --engine vllm --start --replicas 2
nebula model start qwen-7b --replicas 2
nebula model stop qwen-7b
nebula model scale-model qwen-7b --replicas 4
nebula model delete qwen-7b

# 通过 Platform Control API 直接加载/扩缩/优雅排空
nebula model load --name "Qwen/Qwen2.5-7B-Instruct" --uid qwen-7b --replicas 1 --tensor-parallel-size 1
nebula scale --id qwen-7b --replicas 2
nebula drain --model-uid qwen-7b --replica-id 0
nebula drain --node-id gpu-node-01

# 硬件池管理
nebula pool list
nebula pool create prod-h100 --platform nvidia-cuda --nodes gpu-node-01 --nodes gpu-node-02

# 推理冒烟测试（单次非交互，适合脚本与 Agent 验证）
nebula chat -m qwen-7b --message "Hello, reply with OK." --max-tokens 16

# 网关日志流
nebula logs --lines 200
nebula logs -f
```

---

## 6. 退出码约定

| 退出码 | 含义 |
| --- | --- |
| `0` | 命令执行成功（`observe doctor` 无 `FAIL` 项） |
| `1` | 通用错误（网络不可达、Key/Node 不存在、API 返回错误） |
| `2` | `nebula observe doctor` 检测到 `FAIL` 级集群故障 |
