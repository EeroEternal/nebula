# Nebula CLI 使用手册

Nebula 是纯无头（Headless）、CLI-First、零 BFF 依赖的推理编排平台。核心二进制为 `nebula`，同时支持客户端管理/观测与控制面服务启动（`nebula serve meta`）。所有命令均原生支持 `--json`（`--output json`）、结构化错误信封与确定性语义退出码，便于人类运维、自动化脚本与 AI Agent 可靠调用。

---

## 1. 全局参数与环境变量

| 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--meta-endpoint`（别名 `--etcd-endpoint`） | `NEBULA_META_ENDPOINT`（兼容 `ETCD_ENDPOINT`） | `nebula://127.0.0.1:2380` | MetaStore 地址，支持 `nebula://`、`etcd://`、`local://`、`memory://`（逗号分隔多端点） |
| `--gateway-url` | `NEBULA_GATEWAY_URL` | `http://127.0.0.1:8081` | Gateway HTTP 入口 |
| `--router-url` | `NEBULA_ROUTER_URL` | `http://127.0.0.1:8080` | Router HTTP 入口 |
| `--scheduler-url` | `NEBULA_SCHEDULER_URL` | `http://127.0.0.1:8082` | Scheduler HTTP 入口 |
| `--kv-url` | `NEBULA_KV_MANAGER_URL` | `http://127.0.0.1:9000` | 原生 Rust Nebula KV Cache Manager HTTP 入口 |
| `--token` | `NEBULA_GATEWAY_TOKEN` | 无 | `Authorization: Bearer` 令牌 |
| `--request-timeout` | `NEBULA_REQUEST_TIMEOUT_SECS` | `15` | HTTP 请求超时（秒） |
| `-o, --output <table\|json>` / `--json` | — | `table` | 全局输出格式（`--json` 时 `stdout` 仅输出纯 JSON） |

---

## 2. 控制面启动（`nebula serve`）与自省（`version` / `capabilities`）

```bash
# 一键零依赖单二进制全栈（进程内运行 WAL MetaStore + Scheduler + Gateway 含内嵌 Router，无需外部二进制）
nebula up --data-dir /tmp/nebula-meta --auth-disabled

# 按角色进程内启动（meta / kv / scheduler / router / gateway 均已内嵌进 nebula 单二进制；node 仍为独立 GPU 代理）
nebula serve meta --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta
nebula serve kv --listen 0.0.0.0:9000 --l1-max-mb 5120 --l2-disk-dir /nvme/nebula-kv --l2-max-mb 65536
nebula serve scheduler --listen-addr 0.0.0.0:8082
nebula serve router --listen-addr 0.0.0.0:8080
nebula serve gateway --listen-addr 0.0.0.0:8081
nebula serve node --node-id gpu-01

# 启动内置 MCP Server（JSON-RPC 2.0 over stdio，供 Claude / Cursor / Antigravity / OpenClaw 直连）
nebula serve mcp

# 3 节点 Raft 高可用集群
PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
nebula serve meta --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1

# 千卡/万卡 Watch Fan-out 代理层
nebula serve meta --listen 0.0.0.0:2380 --proxy-upstream "nebula://m1:2381,nebula://m2:2382,nebula://m3:2383"

# 多集群上下文管理（~/.config/nebula/contexts.json）
nebula context set prod --meta-endpoint "nebula://m1:2381,nebula://m2:2382,nebula://m3:2383" --gateway-url "http://gw:8081"
nebula context use prod
nebula context list --json

# Agent 自省与 Shell 补全
nebula version --json
nebula capabilities --json
nebula completions zsh > ~/.zsh/completions/_nebula
```

---

## 3. 观测、实时面板与诊断（`observe` / `top` / `capacity` / `slo` / `canary` / `audit`）

详见 [`observability.md`](./observability.md)。

```bash
nebula observe overview [--summary] --json
nebula observe doctor [--meta-only] --json
nebula observe kv --json
nebula observe latency --component router --json
nebula observe metrics --component all --filter kv --json
nebula observe watch --prefix /endpoints/ --limit 20 --json
nebula observe traces --limit 20 --json

# 内置流式并发压测（TTFT / TPOT / E2E p50/p95/p99 与 tok/s）
nebula benchmark -m qwen-7b --requests 16 --concurrency 4 --json

# 原生 Rust KV Cache 管理（stats / lookup / pin / unpin / clear）
nebula kv stats --json
nebula kv lookup qwen-7b --tokens 1,2,3 --json
nebula kv pin qwen-7b-0 --tokens 1,2,3 --tier L1Dram --ttl-sec 300 --json
nebula kv unpin qwen-7b-0 --tokens 1,2,3 --json
nebula kv clear qwen-7b-0 --tier L1Dram --json

# 实时终端仪表盘（支持 --once --json）
nebula top --interval 2
nebula capacity --json

# 治理、审计与异步任务
nebula slo get qwen-7b --json
nebula slo eval qwen-7b --json        # 违约时返回退出码 2
nebula canary list --json
nebula audit --limit 50 --json
nebula operation get <op_id> --json
nebula operation events <op_id> --json
```

---

## 4. 节点、端点、缓存与磁盘直连观测（零 BFF）

```bash
nebula node list --json
nebula node get gpu-node-01 --json
nebula endpoint list [--model qwen-7b] --json
nebula cache list [--node gpu-node-01] --json
nebula disk status --json
```

---

## 5. GitOps 声明式集群管理与生命周期（`plan` / `apply` / `model` / `scale` / `drain` / `pool` / `chat`）

支持多资源 YAML/JSON 声明式清单（`pools`、`slos`、`models`，自动兼容旧版单模型 `ModelLoadRequest` JSON）。所有变更命令均支持 `--dry-run`，异步部署/扩缩容支持 `--wait --timeout <secs>` 与 `--idempotency-key`：

```bash
# 预览与当前 MetaStore 的 diff + GPU/VRAM 容量预检（不修改状态）
nebula plan -f cluster.yaml [--json]

# 幂等收敛 HardwarePools -> SLOs -> Models（支持 --dry-run / --wait）
nebula apply -f cluster.yaml --dry-run
nebula apply -f cluster.yaml --wait --timeout 180
```

```bash
# 声明式部署（替代原 BFF 模板）
nebula apply -f model.json --dry-run --json
nebula apply -f model.json --wait --timeout 180 --idempotency-key "<uuid>" --json

# 命令式模型操作
nebula model list --json
nebula model get qwen-7b --json
nebula model load --name "Qwen/Qwen2.5-7B-Instruct" --uid qwen-7b --replicas 1 --wait --json
nebula model scale qwen-7b --replicas 2 --wait --json
nebula model stop qwen-7b --dry-run --json

# 优雅排空与硬件池
nebula drain --node-id gpu-node-01 --dry-run --json
nebula drain --model-uid qwen-7b --replica-id 0 --json
nebula pool list --json
nebula pool create prod-gpu --platform nvidia-cuda --nodes gpu-01 --dry-run --json

# 单次推理冒烟测试
nebula chat -m qwen-7b --message "Reply with OK." --max-tokens 16
```

---

## 6. 控制面 MetaStore 与 Raft（`nebula meta`）

```bash
nebula meta raft-status --json
nebula meta list /deployments/ --values --limit 50 --json
nebula meta get /nebula/election/scheduler --json
nebula meta put /tenants/demo '{"enabled":true}' --expected-revision 0 --dry-run --json
nebula meta delete /tenants/demo --dry-run --json
```

---

## 7. Agent 契约：错误信封与确定性退出码

在 `--json` 模式下，任何失败均向 `stderr` 输出统一 JSON 错误信封：
```json
{
  "ok": false,
  "error": {
    "code": "CONFLICT",
    "http_status": 409,
    "message": "CAS failed ...",
    "retryable": true,
    "hint": "Re-read the key with `nebula meta get --json` and retry."
  }
}
```

| 退出码 | 语义 |
| --- | --- |
| `0` | 成功（带 `--wait` 时表示副本已收敛至 Ready） |
| `1` | 通用错误 / 网络错误 / HTTP 4xx/5xx |
| `2` | `observe doctor` 检出 `FAIL` 或 `slo eval` 违约 |
| `3` | 资源不存在（Not Found） |
| `4` | 乐观锁 CAS 冲突（`--expected-revision` 不匹配）或 HTTP 409/412 |
| `5` | `--wait` 收敛超时 |
