# Nebula 核心特性与能力全景（v2.1）

Nebula 是纯 Rust 实现的**无头（Headless）、CLI-First、零 PostgreSQL、零 MetaStore 强依赖**大模型推理编排平台，面向从单卡研发机到千卡/万卡 GPU/NPU 集群的全生命周期运维与高性能推理调度。

---

## 特性全景速览

| 能力域 | 核心特性 | 入口 / 组件 |
|---|---|---|
| **单二进制全栈** | 单一 `nebula` 可执行文件内嵌控制面全角色，零外部数据库依赖 | `nebula up` / `nebula serve {meta,kv,scheduler,router,gateway,node,mcp}` |
| **可插拔 MetaStore & HA** | 内存 / CRC32 WAL+Snapshot / 3 节点 OpenRaft 共识 / Watch Fan-out Proxy | `crates/meta`、`nebula serve meta`、`nebula meta` |
| **多引擎与异构算力** | 统一纳管 **vLLM / SGLang / xengine / TokenSpeed**；支持 CUDA、Ascend NPU、T-Head PPU SAIL | `crates/node`、`crates/k8s-controller`、`HardwarePool` |
| **原生 Rust 分层 KV 缓存** | L1 DRAM + L2 NVMe 真实 KV 存储、跨副本零拷贝前缀去重与共享读、Pin/Unpin 租约、租户配额 | `crates/kv`、`nebula serve kv`、`nebula kv` |
| **状态感知路由与 PD 分离** | 最长前缀匹配、`sha256_cbor` 哈希对齐、会话亲和与软逃逸、Tool-Pause L1 钉死、`pd_split` | `crates/router`、`nebula observe kv` |
| **统一推理网关与治理** | OpenAI & Anthropic 双协议、零热路径 MetaStore 读取、集群配额分片、SLO、Canary、审计 | `crates/gateway`、`nebula slo`、`nebula canary`、`nebula audit` |
| **GitOps & Agent 原生** | YAML/JSON 声明式 `plan`/`apply`、Evolith 配方直消费、内置 MCP Server、`--json` 与确定性退出码 | `nebula plan`、`nebula apply`、`nebula serve mcp` |
| **端到端可观测性** | 集群诊断、实时终端面板、流式压测、零 PII 流量形态采样、Prometheus 与 OTLP 链路追踪 | `nebula observe`、`nebula top`、`nebula benchmark` |

---

## 1. 单二进制无头控制面（Zero External Dependencies）

- **一键本地起全栈**：`nebula up` 在单个进程内同时启动 WAL MetaStore、Scheduler 与内置 Router 的 Gateway，无需安装 PostgreSQL、MetaStore 或前端服务。
- **按角色独立部署**：生产环境可通过同一个 `nebula` 二进制按角色拆分进程部署（`nebula serve meta`、`kv`、`scheduler`、`router`、`gateway`、`node`、`mcp`）。
- **多集群上下文管理**：通过 `nebula context set/use/list` 在 `~/.config/nebula/contexts.json` 中切换开发、测试与生产集群。
- **Shell 补全**：`nebula completions <bash|zsh|fish|powershell|elvish>` 一键生成自动补全脚本。

---

## 2. 可插拔 MetaStore 与万卡级高可用（`crates/meta`）

- **唯一控制面权威**：所有集群状态（`/models/`、`/deployments/`、`/placements/`、`/endpoints/`、`/pools/`、`/slos/`、`/tenants/` 等）均以 MetaStore 为单一事实来源，写入方严格单主并带版本号 CAS 保护。
- **四种运行模式按规模平滑演进**：
  1. **纯内存模式**：临时开发/测试零盘开销。
  2. **单机持久化 WAL + Snapshot**：CRC32 校验追加写日志，重启秒级恢复。
  3. **3 节点 OpenRaft 高可用集群**：自动选主、日志复制与节点故障切换；`/stats/`、`/download_progress/` 等高频临时遥测默认走非持久化快速通道，不拖慢 Raft 状态机。
  4. **Watch Fan-out Proxy + 前缀路由分片**：通过 `--proxy-upstream` 部署无状态扇出代理层并本地镜像热前缀，将千级/万级节点 Watch 连接从共识层隔离；支持通过 `--route prefix=uri` 拆分冷热分片，同时保留原生 `nebula://` 后端兼容。

---

## 3. 多引擎对齐与异构算力池化

- **四大推理引擎统一纳管**：
  - **vLLM**：前缀缓存、ZMQ KV 事件、`cache_salt` 租户隔离、LoRA、投机解码、休眠模式与有界批处理调参。
  - **SGLang**：TP 与显存比例映射、前缀缓存与多副本编排。
  - **XEngine（原生适配）**：支持 TP 最高 `16`、自动前缀缓存（APC）、`--max-prefill-chunk`、`DFly2` / ngram 投机解码、受白名单校验的 `ModelConfig.extra_env`（`XENGINE_*` / `FLASHINFER_*` / `PRIMS_*` / `ASCEND_*` / `HCCL_*`）、`qwen4_moe` / `hy4_flash` 架构，以及 **NVIDIA CUDA / Ascend NPU / T-Head PPU SAIL** 后端（非 CUDA 后端自动跳过 NVIDIA GPU 注入）。
  - **TokenSpeed**：原生服务参数映射、块粒度对齐与指标采集。
- **双执行面支持**：支持裸机/Docker 宿主机代理（`crates/node`）与 Kubernetes 控制器（`crates/k8s-controller`，一副本一 Pod，K8s 仅作执行面）。
- **算力池化（HardwarePool）与优雅排空**：按硬件族/角色划分算力池，通过部署 `allowed_pools` 约束调度落点；支持 `nebula drain --node-id <node>` 整机排空与 `--model-uid <uid> --replica-id <id>` 副本级排空，变更期先摘流再停机。

---

## 4. 原生 Rust 分层 KV Cache 管理（`crates/kv`）

Nebula 内置纯 Rust 实现的全栈 KV Cache 管理服务 `nebula serve kv`，不依赖任何外部 Python/Docker 缓存组件：

- **L1 Host DRAM + L2 Local NVMe/Disk 两级存储**：支持分别声明容量上限，L1 满载时按 LRU 自动溢出至 L2 磁盘，命中 L2 时自动热提升回 L1；支持 `local_cpu_size_gb: 0` 的纯 NVMe 旁路模式。
- **跨副本零拷贝前缀去重与共享读取**：
  - 适用于 `topology: replicated`（如多副本 `xengine` / `vllm` / `sglang`）与 `topology: pd_split`。
  - 同模型（`model_uid`）不同副本写入相同 `chunk_hash` 时零拷贝复用底层 `Bytes` 缓冲区，不重复占用 L1 内存（通过 `nebula_kv_dedup_hit_total` 可观测）。
  - 冷副本可通过 `GET /v1/kv/shared/{model_uid}/{chunk_hash}` 或 `GET /v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}` 自动回退读取兄弟副本已写入的前缀块（`nebula_kv_shared_get_hit_total`）。
- **细粒度生命周期控制（Pin / Unpin / Clear）**：
  - 支持带 TTL（`30..=1800` 秒）的 Pin 租约，保护热系统提示词或 Coding Agent 工具调用停顿期间的前缀不被 LRU 淘汰。
  - 支持显式 `POST /v1/kv/unpin` 与 `nebula kv unpin` 提前释放租约，以及按副本/层级清理（`clear`）。
- **多租户隔离与配额**：支持按 `x-nebula-tenant-id` 限制单租户总字节配额（超限返回 `429`）。
- **CLI 与可观测集成**：提供 `nebula kv {stats,lookup,pin,unpin,clear}`（支持 `--json`）及 `/metrics` Prometheus 指标。详细接入协议见 [`../dev/nebula-kv-connector.md`](../dev/nebula-kv-connector.md)。

---

## 5. 状态感知路由与 PD 分离（`crates/router`）

- **零热路径 MetaStore 读取**：Gateway 与 Router 热路径仅读取内存响应式快照（`/endpoints/` Watch 推送），MetaStore 短暂抖动不阻塞在线推理。
- **前缀亲和与联合代价调度**：
  - 通过 ZMQ 订阅引擎 KV 事件（`BlockStored` / `BlockRemoved` / `AllBlocksCleared`）维护 `PrefixIndex`，结合 `sha256_cbor` 与共享 `NEBULA_KV_HASH_SEED` 实现跨副本精确块哈希对齐。
  - 自动从 KV 事件对齐引擎 `block_size`，综合“节省的 Prefill 计算量”与“副本队列等待代价”联合打分，并支持多租户 `cache_salt` 隔离。
- **会话亲和、软逃逸与 Tool-Pause 保护**：
  - 识别多轮对话与 Coding Agent 的 `finish_reason == "tool_calls"` 停顿窗口，自动建立单次延续租约并异步向 `nebula serve kv` 发起 L1 Pin；当目标副本过载或发生抢占时触发软逃逸，避免尾部雪崩。
- **P2C 均衡、冷启动坡道与熔断**：新加入副本受冷启动保护坡道平滑接流；基于滑动窗口抢占惩罚与熔断机制隔离异常副本。
- **PD 分离（`pd_split`）**：支持显式声明 `prefill` / `decode` 角色副本池，基于 `nebula serve kv` `/v1/kv/lookup` 暖信号与本地显存命中两级亲和分流，支持锁定 revision 一致性与退化告警。

---

## 6. 统一推理网关与企业级治理（`crates/gateway`）

- **OpenAI & Anthropic 双协议兼容**：支持 `/v1/chat/completions`、`/v1/completions`、`/v1/models` 及 `/v1/messages`，全链路零拷贝 SSE 流式转发。
- **多租户认证与分布式配额分片**：MetaStore 托管 API Key、模型级 ACL 与集群动态分片限流（RPS / 并发 / Pin 配额），支持 fail-closed / fail-open 策略。
- **有界公平准入队列**：按租户份额与多轮对话深度优先调度，限制冷热抢占，防止高并发打垮引擎显存。
- **SLO 与灰度治理**：支持声明式可用率 / TTFT / TPOT SLO 目标并通过 `nebula slo eval` 实时验收（违约返回退出码 `2`）；支持 Canary 灰度发布与审计日志查询（`nebula audit`）。
- **Evolith 闭环与零 PII 流量采样**：Gateway 内置可选的零开销 `ShadowShapeRecorder`（仅记录输入/输出长度分布与并发形态，不记录任何用户文本），配合 `nebula observe shadow-shapes` 供离线优化器生成部署配方。

---

## 7. GitOps、AI Agent 原生接口与可观测性

- **声明式 GitOps**：`nebula plan -f` 预览变更差异与 GPU/VRAM 容量预检；`nebula apply -f --dry-run` / `--wait` 幂等收敛集群资源（`pools`、`slos`、`models`），原生兼容 Evolith 导出的 `nebula-deployment.json`。
- **内置 MCP Server**：`nebula serve mcp` 通过 stdio 暴露 JSON-RPC 2.0 工具集，Claude、Cursor、Antigravity、OpenClaw 等 AI Agent 可直接完成健康诊断、容量核查、GitOps 预览与发布。
- **确定性机器契约**：所有 CLI 命令支持 `--json`（`stdout` 仅输出合法 JSON），错误返回结构化信封与确定性退出码（`0..5`）。
- **开箱即用观测与压测**：`nebula observe {overview,doctor,kv,latency,metrics,watch,traces,shadow-shapes}`、`nebula top` 实时终端面板、`nebula capacity` 容量快照、`nebula benchmark` 流式并发压测。
