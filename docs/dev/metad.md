# Pluggable MetaStore & `nebula-metad`

> 控制面元数据与协调内核：可插拔、可组合、从单机平滑演进至千卡/万卡集群。Keyspace 边界见 [`metastore.md`](./metastore.md)。

## 1. 分层与边界

全仓库业务组件（`nebula-router` / `nebula-gateway` / `nebula-node` / `nebula-scheduler` / `nebula-bff` / `nebula-k8s-controller`）统一通过 `nebula-meta::MetaStoreHandle`（基于 `MetaStore` trait）访问控制面，不再绑定具体后端实现：

| 层 | 模块 | 职责与可插拔边界 |
| --- | --- | --- |
| 统一抽象与工厂 | `types.rs`, `handle.rs` | `MetaStore` trait（KV / Prefix Snapshot / Guarded CAS / Watch / Shared Lease）与 URI 工厂 `MetaStoreHandle::connect` |
| 确定性状态机 | `command.rs`, `engine.rs` | 纯内存 `BTreeMap` 索引 + 65K 环形 Watch 历史缓冲 + 显式时间戳 `MetaCommand`，状态机内部无系统时钟依赖 |
| 持久化 / 共识层 | `wal.rs`, `raft.rs` | 单机：`NullStorage` / CRC32 `WalStorage` + Snapshot 压缩；多节点 HA：`RaftMetaStore`（OpenRaft 共识 + Follower 写转发 + Leader-only 租约驱逐） |
| 组合与缩放层 | `router.rs`, `cache.rs` | `PrefixRouterMetaStore`（最长前缀匹配冷热分流/多分片）与 `CachedMetaStore`（Read-Through + Watch 扇出代理） |
| 传输与独立服务 | `server.rs`, `remote.rs`, `bin/nebula-metad.rs` | HTTP/SSE 服务端（`build_router(Arc<dyn MetaStore>)`）与多端点故障转移客户端 `RemoteMetaStore` |

## 2. 规模演进与组合拓扑

### 单机 / 开发 / 边缘（零外部依赖）
- 进程内纯内存：`NEBULA_META_ENDPOINT=memory://`
- 进程内嵌入式 WAL：`NEBULA_META_ENDPOINT=local:///var/lib/nebula/meta`
- 单节点轻量服务：
  ```bash
  nebula-metad --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta \
    --ephemeral-prefixes /stats/,/download_progress/
  ```
  客户端配置 `NEBULA_META_ENDPOINT=nebula://127.0.0.1:2380`。

### 中小集群 HA（3–5 节点内置 Raft）
```bash
PEERS="1=http://m1:2381,2=http://m2:2382,3=http://m3:2383"
nebula-metad --node-id 1 --listen 0.0.0.0:2381 --peers "$PEERS" --data-dir /var/lib/nebula/m1
nebula-metad --node-id 2 --listen 0.0.0.0:2382 --peers "$PEERS" --data-dir /var/lib/nebula/m2
nebula-metad --node-id 3 --listen 0.0.0.0:2383 --peers "$PEERS" --data-dir /var/lib/nebula/m3
```
客户端配置多端点列表（自动故障转移）：
`NEBULA_META_ENDPOINT=nebula://m1:2381,nebula://m2:2382,nebula://m3:2383`。

### 千卡 / 万卡集群（冷热分片 + Watch Fan-out 二级代理）
1. **冷热分片**：通过 `--route /stats/=nebula://stats-shard:2380` 将高频瞬时指标路由至独立分片，主 Raft 集群只承载强一致协调态（`/deployments/`、`/placements/`、`/models/`、`/nebula/election/`）。
2. **Watch 扇出代理层**：在主集群前部署无状态代理节点，单条上游 Watch 扇出给百余台 GPU Node / Router：
   ```bash
   nebula-metad --listen 0.0.0.0:2380 \
     --proxy-upstream nebula://m1:2381,nebula://m2:2382,nebula://m3:2383 \
     --cache-prefixes /endpoints/,/placements/,/models/,/deployments/,/tenants/
   ```

### 支持的后端
只支持内置 MetaStore 后端：`memory://`、`local:///path`、`file:///path`、`nebula://host:2380`、`nebula+https://host:2380` 与逗号分隔多端点。其他 URI scheme 会在连接时 fail-closed。
