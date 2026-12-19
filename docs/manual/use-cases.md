# Nebula 典型应用场景与实操指南（Use Cases）

本文提供 7 个覆盖研发、生产、多副本 KV 共享、PD 分离、异构算力、高可用与 AI Agent 运维的端到端场景。所有命令与配置均对应当前代码实现，可直接按步骤运行。

---

## 场景 1：单机研发与快速验证（零外部依赖 30 秒起全栈）

**适用对象**：本地开发调试、CI 验证、单卡/多卡工作站快速体验，无需安装 MetaStore 或 PostgreSQL。

### 操作步骤

```bash
# 1. 编译统一 CLI 单二进制
cargo build --release --bin nebula

# 2. 启动单进程全栈（内嵌 WAL MetaStore + Scheduler + Gateway 含内嵌 Router）
./target/release/nebula up --data-dir /tmp/nebula-dev --auth-disabled
```

在另一个终端配置环境并验证：

```bash
export NEBULA_META_ENDPOINT="nebula://127.0.0.1:2380"
export NEBULA_GATEWAY_URL="http://127.0.0.1:8081"
export NEBULA_SCHEDULER_URL="http://127.0.0.1:8082"

# 自检集群健康、能力与实时面板
nebula observe doctor --json
nebula capabilities --json
nebula top --once

# 加载并对话验证（需有已注册 GPU node）
nebula chat -m qwen-7b --message "Hello Nebula"

# 轻量流式并发压测（输出 TTFT / TPOT / E2E p50/p95/p99 与 tok/s）
nebula benchmark -m qwen-7b --requests 16 --concurrency 4 --max-tokens 64 --json
```

---

## 场景 2：双 `xengine`（或多副本）长前缀共享与去重（Coding Agent / RAG）

**适用对象**：多个 `xengine`（或 `vllm` / `sglang`）副本服务同一模型，请求携带大量重复系统提示词、代码库上下文或知识库文档，希望跨副本共享已计算的 KV 前缀并避免 L1 内存重复存储。

### 架构流向

1. `nebula serve kv` 提供统一的 L1 Host DRAM + L2 NVMe 共享存储与全局索引；
2. 两个 `xengine` 副本通过 `topology: replicated` + `kv_sharing` 共享同一个 `NEBULA_KV_HASH_SEED` 与 `NEBULA_KV_MANAGER_URL`；
3. Router 优先按 ZMQ `PrefixIndex` 做 L0 GPU 前缀亲和调度；当热点副本队列繁忙、请求被分流至兄弟副本时，兄弟副本通过 `GET /v1/kv/shared/{model_uid}/{chunk_hash}` 复用已卸载的前缀 KV，写入同前缀时自动零拷贝去重。

### 操作步骤

```bash
# 1. 启动原生 Rust KV Cache Manager（8 GiB L1 DRAM + 64 GiB L2 NVMe + ZMQ L0 事件订阅）
export NEBULA_KV_HASH_SEED=42
export NEBULA_KV_MANAGER_URL="http://127.0.0.1:9000"

nebula serve kv \
  --listen 0.0.0.0:9000 \
  --l1-max-mb 8192 \
  --l2-disk-dir /nvme/nebula-kv \
  --l2-max-mb 65536 \
  --pin-timeout-sec 300 \
  --zmq-bind tcp://0.0.0.0:5557
```

通过 Gateway Platform API 注册模型并启动带 `kv_sharing` 的双副本 `xengine` 部署：

```bash
# 2. 注册模型规格（或使用 nebula model create / nebula apply）
curl -sf -X POST "http://127.0.0.1:8081/platform/v1/models" \
  -H 'Content-Type: application/json' \
  -d '{
    "model_uid": "qwen25-7b-xengine",
    "model_name": "Qwen/Qwen2.5-7B-Instruct",
    "engine_type": "xengine"
  }'

# 3. 启动 2 个 replicated xengine 副本并开启原生 Rust KV 共享与去重
curl -sf -X POST "http://127.0.0.1:8081/platform/v1/models/qwen25-7b-xengine/start" \
  -H 'Content-Type: application/json' \
  -d '{
    "replicas": 2,
    "topology": "replicated",
    "kv_sharing": {
      "remote_url": "http://127.0.0.1:9000",
      "serde": "naive",
      "local_cpu_size_gb": 8,
      "local_disk_path": "/nvme/nebula-kv",
      "local_disk_size_gb": 64,
      "pin_timeout_sec": 300,
      "pin_budget_gb": 2
    }
  }'

# 4. 运维查询 KV 命中、去重与生命周期控制
nebula kv stats
nebula kv lookup qwen25-7b-xengine --tokens 1,2,3 --json
nebula kv pin qwen25-7b-xengine-0 --tokens 1,2,3 --tier L1Dram --ttl-sec 600
nebula kv unpin qwen25-7b-xengine-0 --tokens 1,2,3
nebula kv clear qwen25-7b-xengine-0 --tier L1Dram
```

> 引擎侧 HTTP Connector 对接细节与 `sha256_cbor` 哈希对齐参考实现见 [`../dev/nebula-kv-connector.md`](../dev/nebula-kv-connector.md)。

---

## 场景 3：生产级 PD 分离（`pd_split`）降低首字延迟并稳定生成速度

**适用对象**：长输入（16K–128K tokens）与高并发生成混跑，单池混部时 Prefill 长计算会阻塞 Decode 吐字导致 TPOT 抖动。

### 配置示例（`pd-split-model.json`，对应 `POST /platform/v1/models/{uid}/start`）

```json
{
  "replicas": 2,
  "min_replicas": 2,
  "max_replicas": 2,
  "topology": "pd_split",
  "replica_specs": [
    { "role": "prefill", "node_id": "gpu-node-01", "gpu_indices": [0] },
    { "role": "decode",  "node_id": "gpu-node-01", "gpu_indices": [1] }
  ],
  "kv_sharing": {
    "remote_url": "http://127.0.0.1:9000",
    "serde": "naive",
    "local_cpu_size_gb": 16,
    "pin_timeout_sec": 300,
    "pin_budget_gb": 4
  }
}
```

### 部署与验证

```bash
# 确保 Router 开启暖信号查询与 Tool-Pause L1 Pin
export NEBULA_KV_MANAGER_URL="http://127.0.0.1:9000"

# 注册模型并按 StartDeploymentRequest 启动 pd_split 拓扑
curl -sf -X POST "http://127.0.0.1:8081/platform/v1/models" \
  -H 'Content-Type: application/json' \
  -d '{"model_uid":"qwen25-32b-pd","model_name":"Qwen/Qwen2.5-32B-Instruct","engine_type":"vllm"}'

curl -sf -X POST "http://127.0.0.1:8081/platform/v1/models/qwen25-32b-pd/start" \
  -H 'Content-Type: application/json' \
  -d @pd-split-model.json

# 观察前缀命中、暖路由比例与二维 SLO（TTFT + TPOT）达标情况
nebula observe kv --json
nebula slo eval qwen25-32b-pd --json
```

---

## 场景 4：异构算力池化与国产芯片/多引擎混部（CUDA + Ascend NPU / PPU）

**适用对象**：集群同时包含 NVIDIA GPU 池、Ascend NPU 或 T-Head PPU SAIL 池，需要按算力池隔离模型调度，并向 `xengine` 透传特定后端环境变量或投机解码参数。

### 配置示例（`heterogeneous-cluster.yaml`）

```yaml
api_version: nebula/v1
pools:
  - pool_id: pool-cuda-h100
    display_name: NVIDIA H100 Pool
    role: general
    node_ids: ["cuda-node-01", "cuda-node-02"]
  - pool_id: pool-ascend-npu
    display_name: Ascend NPU Pool
    role: general
    node_ids: ["ascend-node-01"]
slos:
  - model_uid: qwen4-moe-npu
    availability_target: 0.995
    ttft_p95_ms: 600.0
models:
  - model_uid: qwen4-moe-npu
    model_name: Qwen/Qwen4-MoE
    engine_type: xengine
    replicas: 1
    node_id: ascend-node-01
    config:
      tensor_parallel_size: 8
      max_prefill_chunk: 4096
      extra_env:
        XENGINE_BACKEND: ascend
        ASCEND_RT_VISIBLE_DEVICES: "0,1,2,3,4,5,6,7"
```

### 部署与核查

```bash
# 预览差异与显存/卡数容量预检
nebula plan -f heterogeneous-cluster.yaml

# 干跑确认无误后正式收敛
nebula apply -f heterogeneous-cluster.yaml --dry-run
nebula apply -f heterogeneous-cluster.yaml --wait

# 查看各算力池与节点剩余容量
nebula capacity --json
nebula node list --json
```

---

## 场景 5：GitOps 声明式交付与 Evolith 配方闭环优化

**适用对象**：团队以 Git 仓库管理集群配置，并结合离线优化器（如 Evolith）根据生产真实流量分布持续迭代模型部署参数。

### 闭环步骤

```bash
# 1. Gateway 侧开启零 PII 流量形态采样（不落盘任何 prompt 文本）
export NEBULA_SHADOW_SHAPE_LOG_PATH="/var/log/nebula/shadow-shapes.jsonl"

# 2. 离线聚合生产流量输入/输出长度分位数（p50/p95/p99）
nebula observe shadow-shapes -f /var/log/nebula/shadow-shapes.jsonl --json

# 3. 直接消费 Evolith 导出的 nebula-deployment.json，预览并上线
nebula plan -f nebula-deployment.json --json
nebula apply -f nebula-deployment.json --wait --idempotency-key release-2026-12-08
```

---

## 场景 6：生产 3 节点 Raft 高可用与千卡/万卡级扩展

**适用对象**：生产环境要求控制面零单点故障，以及大规模 GPU 节点 Watch 连接扇出隔离。

### 部署架构

```bash
# 1. 在 m1 / m2 / m3 启动 3 节点 OpenRaft MetaStore 集群
PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
nebula serve meta --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1 --bootstrap
nebula serve meta --node-id 2 --listen 0.0.0.0:2382 --peers "$PEERS" --data-dir /var/lib/nebula/m2
nebula serve meta --node-id 3 --listen 0.0.0.0:2383 --peers "$PEERS" --data-dir /var/lib/nebula/m3

# 2. 部署无状态 Watch Fan-out Proxy 层（承接百/千级 GPU 节点与多活 Gateway/Router）
nebula serve meta \
  --listen 0.0.0.0:2380 \
  --proxy-upstream "nebula://m1:2381,nebula://m2:2382,nebula://m3:2383"

# 3. 多活启动 Scheduler（自动选主防脑裂）、Gateway、Router 与 KV Manager
nebula serve kv --listen 0.0.0.0:9000 --l1-max-mb 32768
nebula serve scheduler --listen-addr 0.0.0.0:8082
nebula serve gateway --listen-addr 0.0.0.0:8081
```

### 日常无损运维

```bash
# 查看 Raft 共识健康与集群总览
nebula meta raft-status --json
nebula observe overview --summary --json

# GPU 节点维护前优雅排空（先摘流，等待在途请求完成）
nebula drain --node-id gpu-node-03 --json
```

---

## 场景 7：AI Agent / IDE 自治运维（内置 MCP Server）

**适用对象**：通过 Claude Desktop、Cursor、Antigravity 或自动化运维 Agent 直接查询、诊断并安全变更 Nebula 集群。

### 配置 MCP 客户端

在支持 MCP（Model Context Protocol）的客户端中注册 `nebula serve mcp`：

```json
{
  "mcpServers": {
    "nebula": {
      "command": "/usr/local/bin/nebula",
      "args": ["serve", "mcp"],
      "env": {
        "NEBULA_META_ENDPOINT": "nebula://127.0.0.1:2380",
        "NEBULA_GATEWAY_URL": "http://127.0.0.1:8081",
        "NEBULA_SCHEDULER_URL": "http://127.0.0.1:8082",
        "NEBULA_GATEWAY_TOKEN": "your-operator-token"
      }
    }
  }
}
```

### Agent 标准自动化工作流

1. **只读自省与排障**：调用 `nebula_observe_doctor` / `nebula_capacity` / `nebula_observe_overview` 或 CLI `nebula observe doctor --json`。
2. **变更前预检**：调用 `nebula_plan` 或 `nebula plan -f manifest.yaml --json` 核查差异与显存余量。
3. **带退出码门禁执行**：所有 CLI 命令在异常时返回确定性退出码（`0` 成功、`1` 通用错误、`2` SLO/健康违约、`3` 资源不存在、`4` 冲突、`5` 超时），无需解析自然语言日志即可在脚本与 Agent 中可靠决策。
