# 生产 MetaStore 三节点（运维手册）

> **给谁看：** 要把控制面从单节点 WAL 切到 3 节点 Raft 多数派的实施/运维。旁路演练结论见 [`../dev/ha/report.md`](../dev/ha/report.md)。  
> **不做：** 本文不替你在生产机上直接改集群；不写内网 IP / 密钥。开发默认仍单节点即可。

## 是什么、能干什么

Nebula 控制面把声明式状态放在内置 MetaStore（`crates/meta`）。单节点挂了，Scheduler/Router/Gateway/Node 的 list/watch 都会断。三节点 Raft 多数派：任挂一台，读写与选主仍可用。

客户端使用逗号分隔多地址：`NEBULA_META_ENDPOINT=nebula://meta1:2381,nebula://meta2:2381,nebula://meta3:2381`（见 `deploy/nebula.env.example`）。

## 拓扑约定

三台主机（或三容器）各跑一个 `nebula serve meta` / `metad --node-id --peers`：

| 角色 | 端口（惯例） |
|------|----------------|
| HTTP/SSE + Raft | 2380（或每节点独立端口，如 2381） |

成员 ID 与 `--peers` 必须稳定；生产用固定 DNS 或静态主机名。

## 启动三节点（先旁路验证）

```bash
# 每个节点分别设置自己的 --node-id 和相同 --peers；最低 ID 自动 bootstrap（也可显式 --bootstrap）
nebula serve meta \
  --node-id 1 \
  --listen 0.0.0.0:2381 \
  --data-dir /var/lib/nebula/meta \
  --peers "1=http://meta1:2381,2=http://meta2:2381,3=http://meta3:2381" \
  --bootstrap
```

健康检查与多数派状态：

```bash
nebula meta raft-status --meta-endpoint nebula://meta1:2381,nebula://meta2:2381,nebula://meta3:2381 --json
```

预期：至少两节点 healthy，且存在唯一 Leader。

## 把 Nebula 指到多 endpoint

所有控制面进程（gateway / router / scheduler / node）使用同一配置：

```bash
NEBULA_META_ENDPOINT=nebula://meta1:2381,nebula://meta2:2381,nebula://meta3:2381
```

或 CLI：`--meta-endpoint` 传入同一逗号串。改完滚动重启；确认无进程仍指向旧单节点。

## 从生产单节点迁到三节点（要点）

1. 旁路演练：空 3 节点上验证 raft-status / 杀一台仍读写。
2. 停写窗口：短暂停 Scheduler / Node 写路径（或整体维护窗），避免迁移中途写丢。
3. 备份：保存 `--data-dir` 的 WAL/Snapshot 副本并校验哈希。
4. 在新三节点按相同 keyspace 重新导入关键配置；确认 `/deployments/`、`/placements/`、`/endpoints/`、`/tenants/` 可读。
5. 切客户端：所有 Nebula 进程改为多 `NEBULA_META_ENDPOINT` 并重启；旧单节点只读观察一段时间后下线。
6. 冒烟：Gateway `/healthz`、Scheduler 唯一 leader、推理一条。

## 故障演练（切完后必做）

| 动作 | 预期 |
|------|------|
| 停 1 个 MetaStore 成员 | `raft-status` 仍多数 healthy；Nebula list/watch 不中断 |
| 恢复该成员 | 自动追数据；成员数仍为 3 |
| 同时停 2 个成员 | 集群不可用（预期）；只验证监控告警，勿当验收通过条件 |

接入层（Gateway/Router 多副本、Scheduler 选主）演练仍按 [`module.md`](./module.md)「高可用」与 [`../dev/ha/report.md`](../dev/ha/report.md)。

## 出问题怎么办

| 现象 | 处理 |
|------|------|
| Nebula 连不上 MetaStore | 检查 `NEBULA_META_ENDPOINT` 是否含全部成员、防火墙、证书/明文是否与集群一致 |
| 只有一个 endpoint healthy | 看 Raft peer 网络与磁盘；`nebula meta raft-status` 检查 term/leader |
| 切流后 Placement 异常 | 确认维护窗内无双写；必要时以 MetaStore 为准对账，清孤儿见 [`../dev/metastore.md`](../dev/metastore.md) |
