# Nebula Native KV Cache Connector 协议契约（`crates/kv` ↔ `xengine` / `vllm` / `sglang`）

> 对应实现：[`crates/kv/src/server.rs`](../../crates/kv/src/server.rs)、[`crates/kv/src/manager.rs`](../../crates/kv/src/manager.rs)、[`crates/kv/src/store.rs`](../../crates/kv/src/store.rs)、[`crates/kv/src/kv_hash.rs`](../../crates/kv/src/kv_hash.rs)、[`crates/common/src/model_deployment.rs`](../../crates/common/src/model_deployment.rs)、[`crates/node/src/engine/xengine.rs`](../../crates/node/src/engine/xengine.rs)、[`crates/cli/src/kv_cmd.rs`](../../crates/cli/src/kv_cmd.rs)。

本文定义推理引擎（以多副本 **`xengine`** 为首要目标，同时兼容 `vllm` / `sglang`）接入 Nebula 原生 Rust KV Cache Manager（`nebula serve kv`）的完整协议，实现**双副本/多副本前缀共享、跨副本零拷贝去重、L1 DRAM + L2 NVMe 分层存储与 Pin/Unpin 治理**。

---

## 1. 启动与环境变量契约（Nebula 注入）

当部署声明 `kv_sharing`（无论是 `topology: replicated` 还是 `topology: pd_split`），`node` 与 `k8s-controller` 在启动引擎前会：
1. 等待 `NEBULA_KV_MANAGER_URL` 的 TCP 端口就绪（[`wait_for_kv_manager`](../../crates/common/src/model_deployment.rs)，默认等待 `NEBULA_KV_MANAGER_WAIT_MS=60000`）；
2. 向每个副本注入如下统一环境变量（由 [`kv_sharing_env`](../../crates/common/src/model_deployment.rs) + [`nebula_kv_instance_env`](../../crates/common/src/model_deployment.rs) 生成）：

| 环境变量 | 示例值 | 说明 |
|---|---|---|
| `NEBULA_KV_MANAGER_URL` | `http://127.0.0.1:9000` | `nebula serve kv` HTTP 基地址 |
| `NEBULA_KV_MODEL_UID` | `qwen25-7b` | 模型逻辑唯一标识（共享前缀命名空间） |
| `NEBULA_KV_INSTANCE_ID` | `qwen25-7b-0` | 副本标识，格式固定为 `{model_uid}-{replica_id}` |
| `NEBULA_KV_HASH_SEED` | `42` | 链式 `sha256_cbor` 初始种子，所有副本必须一致 |
| `NEBULA_KV_CHUNK_TOKENS` | `256` | chunk 对齐粒度（tokens/chunk） |
| `NEBULA_KV_SHARE_MODE` | `shared` / `pd_split` | `replicated` 为 `shared`（跨副本读写共享与去重）；`pd_split` 为 `pd_split` |
| `NEBULA_KV_ROLE` | `mixed` / `prefill` / `decode` | 当前副本角色 |
| `NEBULA_KV_SERDE` | `naive` | Tensor 序列化格式（原始连续字节流） |
| `NEBULA_KV_L1_ENABLED` | `true` / `false` | 是否启用 L1 Host DRAM |
| `NEBULA_KV_L1_MAX_GB` | `5` | 声明的 L1 DRAM 配额（GB） |
| `NEBULA_KV_L2_DISK_PATH` | `/nvme/kv` | 可选 L2 本地 NVMe 目录 |
| `NEBULA_KV_L2_MAX_GB` | `128` | 可选 L2 磁盘容量（GB） |
| `NEBULA_KV_PIN_TIMEOUT_SEC` | `300` | 可选 Pin 租约默认 TTL（30–1800 s） |

---

## 2. Chunk Hash 对齐规范（`sha256_cbor`）

所有引擎副本与 `nebula serve kv` 必须产出**字节级一致**的 `chunk_hash`（16 字符小写十六进制，对应 32 字节 SHA-256 的末 8 字节大端）：

1. 根哈希：`none_hash = sha256(cbor_canonical(NEBULA_KV_HASH_SEED))`（文本字符串 CBOR 编码）。
2. 将 `token_ids` 按 `chunk_tokens`（默认 `256`）切片，仅处理满 chunk（尾块不足 `chunk_tokens` 不参与共享键）。
3. 第 `i` 个块：`h_i = sha256(cbor_canonical([parent, token_chunk_i, extra_keys]))`：
   - 第 0 块：`parent = none_hash`；若启用租户隔离 `cache_salt`，`extra_keys = [["cache_salt", salt]]`，否则为 `null`（`0xf6`）。
   - 后续块：`parent = h_{i-1}`，`extra_keys = null`。
4. 外部键：`chunk_hash = h_i[24:32].hex()`（与 [`chunk_hash_hex`](../../crates/kv/src/manager.rs) / [`kv_hash::external`](../../crates/kv/src/kv_hash.rs) 完全一致）。

Python 参考实现（可直接用于 `xengine` connector 对齐校验）：

```python
import hashlib, cbor2

def compute_chunk_hashes(token_ids: list[int], seed: str = "42", chunk_tokens: int = 256, cache_salt: str | None = None) -> list[str]:
    parent = hashlib.sha256(cbor2.dumps(seed, canonical=True)).digest()
    out: list[str] = []
    for i in range(0, len(token_ids) - chunk_tokens + 1, chunk_tokens):
        chunk = token_ids[i : i + chunk_tokens]
        extra = [["cache_salt", cache_salt]] if (i == 0 and cache_salt) else None
        h = hashlib.sha256(cbor2.dumps([parent, chunk, extra], canonical=True)).digest()
        parent = h
        out.append(h[24:32].hex())
    return out
```

---

## 3. HTTP 数据面与控制面 API

### 3.1 数据面（引擎 Connector 读写 KV Tensor 字节）

| 方法与路径 | 请求头 / Body | 响应与语义 |
|---|---|---|
| `PUT /v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}` | Body: 原始 KV tensor 二进制字节（上限 128 MiB）；可选 `x-nebula-token-count`（默认 `chunk_tokens`）、`x-nebula-tenant-id` | `200 OK` 返回 `KvChunkMeta` JSON。底层按 `(model_uid, chunk_hash)` 内容寻址存储唯一物理对象并维护多副本引用集合（`holders`）：同模型其他副本写入相同 chunk 时零拷贝挂载引用、递增 `nebula_kv_dedup_hit_total` 且不重复计费；单个副本 `clear` 仅解除自身引用，最后一个持有副本解除后才真正释放物理字节与租户配额；超租户配额返回 `429`，无可淘汰空间返回 `507`。 |
| `GET /v1/kv/shared/{model_uid}/{chunk_hash}` | — | `200 OK` 返回原始字节流（`x-nebula-kv-tier: L1Dram\|L2Disk`），从同模型**任意副本**命中（命中 L2 时自动提升回 L1）；未命中返回 `404`。**推荐 `xengine` 多副本读路径直接调用此接口**。 |
| `GET /v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}` | — | 优先查本副本，未命中自动回退到同模型兄弟副本（等价跨副本共享读）；返回原始字节流或 `404`。 |
| `HEAD /v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}` | — | `200 OK`（带 `x-nebula-kv-tier`）或 `404`。 |
| `DELETE /v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}` | — | `200 OK` `{"deleted_tokens": N}` 或 `404`（仅解除该副本的持有引用，最后一个持有副本移除时才释放物理字节）。 |

> **容错与重启恢复**：单个推理副本崩溃不影响已卸载到 `nebula serve kv` 的 L1/L2 缓存；当启用 `--l2-disk-dir` 时，每个 L2 `.kv` 块都会原子落盘配套 `.meta.json` sidecar 元数据，即使 **`nebula serve kv` 进程自身重启**也会自动扫描恢复所有未超限的 L2 块、持有副本列表与未过期 Pin 租约（计入 `nebula_kv_l2_recovered_chunks`）。

### 3.2 控制面与运维接口（Router / Control / `nebula kv` CLI）

| 方法与路径 | 请求体 | 响应 |
|---|---|---|
| `POST /v1/kv/lookup` | `{"model_uid": "qwen25-7b", "tokens": [1,2,...]}` | `{"event_id": "...", "model_uid": "...", "matched_tokens": 512, "layout_info": {"qwen25-7b-0": ["L1Dram", 512]}}` |
| `POST /v1/kv/pin` | `{"instance_id": "qwen25-7b-0", "location": "L1Dram", "tokens": [...], "ttl_sec": 300}` | `{"event_id": "...", "num_tokens": 512}` |
| `POST /v1/kv/unpin` | `{"instance_id": "qwen25-7b-0", "tokens": [...]}` | `{"event_id": "...", "num_tokens": 512}` |
| `POST /v1/kv/clear` | `{"instance_id": "qwen25-7b-0", "location": "L1Dram"}` | `{"event_id": "...", "num_tokens": 512}` |
| `GET /v1/kv/stats` | — | `KvStoreStats` JSON（L1/L2 字节与块数、pin、dedup、shared_get、hit/miss、evict） |
| `GET /metrics` | — | Prometheus 文本指标 |
| `GET /healthz` | — | `200 ok` |

---

## 4. 双 `xengine` 实例共享前缀时序

```mermaid
sequenceDiagram
    participant R as Router
    participant Z0 as xengine-0 (GPU 0)
    participant KV as nebula serve kv (L1/L2)
    participant Z1 as xengine-1 (GPU 1)

    R->>Z0: 请求 1 (长系统前缀 + 问题 A)
    Z0->>Z0: Prefill 计算前缀 KV chunks (h0, h1)
    Z0->>KV: PUT /v1/kv/chunks/m/m-0/h0, h1 (异步卸载)
    Z0-->>R: 流式返回答案 A

    R->>Z1: 请求 2 (同前缀 + 问题 B，因 Z0 队列满调度到 Z1)
    Z1->>KV: GET /v1/kv/shared/m/h0, h1
    KV-->>Z1: 200 OK (L1Dram 字节流, shared_get_hit_total++)
    Z1->>Z1: 加载前缀 KV 到 GPU 1，仅对问题 B 做增量 Prefill
    Z1-->>R: 流式返回答案 B
```

---

## 5. 运维与快速联调命令

```bash
# 1. 启动原生 Rust KV Cache Manager（5 GiB L1 DRAM + 可选 L2 NVMe + ZMQ L0 事件订阅）
nebula serve kv \
  --listen 0.0.0.0:9000 \
  --l1-max-mb 5120 \
  --l2-disk-dir /nvme/nebula-kv \
  --l2-max-mb 65536 \
  --zmq-bind tcp://0.0.0.0:5557

# 2. 通过 CLI 查看状态、查询前缀、Pin/Unpin 与清理
nebula kv stats --kv-url http://127.0.0.1:9000
nebula kv lookup qwen25-7b --tokens 1,2,3 --json
nebula kv pin qwen25-7b-0 --tokens 1,2,3 --tier L1Dram --ttl-sec 300
nebula kv unpin qwen25-7b-0 --tokens 1,2,3
nebula kv clear qwen25-7b-0 --tier L1Dram
```

---

## 6. 同机零拷贝演进预留（Phase 2）

当前 HTTP 二进制接口已覆盖跨机与同机联调；当两个 `xengine` 实例部署在同一宿主机多卡上且单块 KV tensor 达数十 MB 时，可在保持上述 `chunk_hash` 与元信息契约不变的前提下，扩展同机共享内存通道：
- `nebula serve kv` 通过 Unix Domain Socket 分配/传递 POSIX `memfd` / `shm` 句柄（`PUT/GET` 仅传 `(shm_name, offset, len)`），引擎进程直接 `mmap` 后执行 `cudaMemcpyAsync`（Pinned Host Memory → HBM），彻底消除 HTTP 拷贝开销。
