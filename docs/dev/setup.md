# Nebula 开发环境设置指南

本文档介绍如何设置 Nebula 项目的开发环境所需的外部依赖。

## 快速克隆（推荐）

为了加快克隆速度，建议使用浅克隆（shallow clone）：

```bash
# 只克隆最近的提交历史
git clone --depth 1 https://github.com/EeroEternal/nebula.git
# 或者克隆特定分支
git clone --depth 1 --branch main https://github.com/EeroEternal/nebula.git
```

这将显著减少克隆时间和磁盘空间占用。

## 依赖项

### 1. Rust

Nebula 需要 Rust 1.92。仓库中的 `rust-toolchain.toml` 会在已安装 `rustup` 的环境中自动选择该版本。

**验证安装：**

```bash
rustc --version
cargo --version
```

### 2. MetaStore

Nebula 使用内置 MetaStore（`crates/meta`），不需要安装任何外部数据库：

```bash
# 单机内嵌 WAL
nebula serve meta --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta

# 或直接构建独立 metad 二进制
cargo build -p meta --bin metad
./target/debug/metad --listen 0.0.0.0:2380 --data-dir /var/lib/nebula/meta
```

默认客户端端点：`NEBULA_META_ENDPOINT=nebula://127.0.0.1:2380`。

### 3. protoc (Protocol Buffers Compiler)

如果项目使用 Protocol Buffers，您需要安装 protoc。

**下载和安装：**

```bash
# 下载 protoc (根据您的操作系统选择合适的版本)
PROTOC_VER=25.1
DOWNLOAD_URL=https://github.com/protocolbuffers/protobuf/releases/download

# Linux
curl -LO ${DOWNLOAD_URL}/v${PROTOC_VER}/protoc-${PROTOC_VER}-linux-x86_64.zip
unzip protoc-${PROTOC_VER}-linux-x86_64.zip -d $HOME/.local
rm protoc-${PROTOC_VER}-linux-x86_64.zip

# macOS
curl -LO ${DOWNLOAD_URL}/v${PROTOC_VER}/protoc-${PROTOC_VER}-osx-x86_64.zip
unzip protoc-${PROTOC_VER}-osx-x86_64.zip -d $HOME/.local
rm protoc-${PROTOC_VER}-osx-x86_64.zip
```

**验证安装：**

```bash
protoc --version
```

## 构建项目

安装完依赖后，您可以构建项目：

```bash
cargo build --workspace --release
```

## 本地 CI

推送前在本机跑门禁（不再使用 GitHub Actions）：

```bash
./scripts/ci.sh
# 可选：release 构建 gateway/router/bff + mock 引擎冒烟（需 docker compose / 本地 metad）
RUN_SMOKE=1 ./scripts/ci.sh
```

需要 `cargo`（`rust-toolchain.toml` 钉死 1.92）和 `protoc`。冒烟脚本见 `scripts/ci_smoke.sh`。

## 运行服务

使用提供的脚本启动所有服务：

```bash
# 启动所有服务
./bin/nebula-up.sh

# 停止所有服务
./bin/nebula-down.sh
```

## 注意事项

- 这些二进制文件不再包含在 Git 仓库中，以减小仓库大小并加快克隆速度
- 请从官方源下载最新稳定版本
- 确保将二进制文件放在 PATH 环境变量包含的目录中
