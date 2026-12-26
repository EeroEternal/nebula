# XEngine 接入

`engine_type: xengine` 适用于新部署。历史 zstep 测试记录只描述当时的版本。旧部署需独立规划迁移，不能直接复用其镜像、命令或验收结果。

## 外部进程与 Compose

在同一受信网络放置一个由 Compose 管理的 XEngine 实例和一个 Nebula 网关。外部实例使用 `xe-server serve --served-model-name chat`，模型目录、GPU 数量及上下文上限由运维配置。引擎端口仅在内部网络开放，网关负责客户端鉴权。此模式要求引擎在内部网络开放不带令牌的模型查询和推理接口。

```sh
export NEBULA_AUTH_TOKENS="${NEBULA_TOKEN:?set a random hex token}:viewer"
nebula up --xengine-url http://xengine:8000 --xengine-model chat
```

两个参数必须成对出现。该模式使用独立的内存 MetaStore，与 `--data-dir` 互斥。UID 遵循 Nebula 模型命名约束，并与 `/v1/models` 返回的 ID 完全相同。禁止对同一 UID 再创建调度器部署。

网关内置路由器从 MetaStore 快照选路。后台任务检查 `/ready` 和 `/v1/models` 的模型身份，确认 `owned_by=xengine` 后注册副本 0，并解析 `/metrics` 的 `xengine:` 指标。实例失去就绪状态或身份不符会撤销端点，恢复后自动重新注册。端点和指标 TTL 为 15 秒。该模式仅提供一个混合副本，支持引擎本地 APC，未自动连接分布式 KV 或 PD 分离。

## 集群托管

Node 启动参数使用 `--xengine-bin`（默认 `xe-server serve`）、`--xengine-docker-image`、`--xengine-model-dir` 和 `--xengine-worker-root`。Kubernetes 使用同一个服务入口。策略环境变量以 `XENGINE_*` 为主，须通过公共配置白名单。Evolith 导出的部署文件可先通过 `nebula plan -f nebula-deployment.json --json` 校验。工具调用依赖模型模板和引擎版本，必须在实际模型上验证输出。

## 构建镜像

执行 `scripts/build_cli_image.sh nebula:local`。脚本按 Cargo.lock 准备临时依赖目录，编译阶段禁用网络。基础镜像及 Debian 包需要可用的镜像源。若 Cargo 缓存已经完整，可设置 `CARGO_NET_OFFLINE=true`。脚本仅在本机生成镜像。

### ZW810E 本地引擎的启动检查

一体化镜像启动本地 XEngine 时使用 `--startup-max-us-per-token 5000`。只有本地引擎通过就绪和模型归属检查后，Nebula 才向回环地址连续发送三个合成请求。每个请求关闭思考，以贪心方式生成 384 个 token。取三次完整请求耗时除以输出数的中位数，包含分词、首 token 和返回开销。不要将该数值与流式 TPOT 直接比较。

超过阈值时，Nebula 先向本地子进程发送 SIGTERM，最多等待 45 秒。子进程退出后只重启一次。再次超限、响应不完整或子进程无法按时停止时，网关不开启。排查时查找启动日志中的 `samples_us_per_token`、`median` 和 `limit`。外接服务不执行这项检查。

默认 MTP 深度为 3。在同一模型与卡组上对照测试时可以通过容器环境变量 `DRAFT_DEPTH=2` 选择两步草稿。保留全部并发和采样参数，同时比较输出吞吐、TTFT、TPOT、显存及探活。调整草稿长度会改变推测解码的工作量。

## 可选的生产遥测导出

在 Node 进程设置绝对路径 `NEBULA_TELEMETRY_DIR`，选择每个节点独占的受保护目录。Node 在原有的 XEngine 指标抓取成功后，把队列长度、活跃请求数、KV 占用率、前缀命中率和抢占计数交给后台任务。队列上限为 32，拥堵时丢弃快照。未设置目录时不启用导出。

要同时采样请求形状，在 XEngine 进程环境或部署的 `extra_env` 中设置 `XENGINE_TRACE_EVERY=100`。当前采集器只会访问 Node 现有的本机 HTTP 引擎地址（127.0.0.1），要求同端口可访问 `/metrics` 和 `/admin/workload`，不跟随重定向，不转发密钥。独立管理端口、要求令牌或跨网络命名空间时，请保持现有安全设置。指标无法抓取时不会写入快照。只有请求接口不可用或缺少引擎提交号时，快照的 `trace` 为 null。

每个模型和副本每分钟最多原子写入一份 `nebula.telemetry.v1` JSON 文件，权限为 0600。按分钟循环覆盖 1,440 个槽位。停止采集后旧文件不会自动删除，请按数据保留策略清理。模型和实例使用哈希标识，文件不含请求正文、Token ID 或访问凭据。将目录以相同文件所有者只读挂载到优化环境，使用 Evolith 的 `xengine-read-telemetry` 查看。Evolith 无需随 Node 启动。
