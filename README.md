# ArcaNet

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)
[![Rust](https://img.shields.io/badge/rust-1.83%2B-orange.svg)](https://www.rust-lang.org)
[![Release](https://img.shields.io/github/v/release/AncientTree/ArcaNet?include_prereleases&label=release)](https://github.com/AncientTree/ArcaNet/releases)

> **让每一本书，都有无数个不会被删除的家。**
>
> 知识属于所有人，不应因为任何一家公司、一台服务器或一个时代而消失。
> 只要还有人在乎，每一本书都值得被永远保存、自由传递。

## 关于 ArcaNet

ArcaNet 是一个基于 Rust 与 libp2p 的去中心化分布式存储网络。它以一个纯守护进程二进制运行，同时支持公网 VPS 中继节点与家用宽带对等节点，通过 Circuit Relay v2 + DCUtR 实现跨 NAT 的节点互联。

> **当前状态**：已发布 `v0.2.0-alpha`（M1 多点在线 + M2 分片存储与 P2P 传输）；当前 `master` 正在开发 M3（统一配置、Canonical 编码 v1、迁移导入基础），随后进行 M4（托盘与 WebUI）与 M5（FTS5 索引与检索）。详见[路线图](#路线图)与 [`docs/后续策划-统一配置与迁移检索.md`](docs/后续策划-统一配置与迁移检索.md)。

## 特性

已实现：

- **持久化身份**：Ed25519 密钥保存在 `<data-dir>/identity.key`，重启后 `PeerId` 不变
- **双传输栈**：QUIC v1（UDP 4001）优先，TCP + Noise + Yamux（TCP 4001）备选
- **节点发现**：Kademlia DHT（`/arcanet/kad/0.1.0`）+ Identify + Ping + AutoNAT
- **内网穿透**：Circuit Relay v2 中继预约与中继连接，DCUtR 自动打洞升级为 UDP 直连
- **自动恢复**：15 秒周期重试中继拨号、预约与目标节点拨号
- **域名支持**：`--bootstrap` 支持 `/dns4/<域名>/...` multiaddr，`--public-ip` 支持 IPv4/IPv6/域名
- **本地分片仓库**：默认 5 GiB 配额，内容寻址 `vault/<id[0..2]>/<chunk_id>`，LRU 淘汰与哈希校验
- **分片 P2P 传输**：`/arcanet/chunk/0.1.0`（CBOR，16 MiB 帧上限）；按条带 K 片重组，容忍任意 2 节点离线
- **Canonical 编码 v1（M3，开发中）**：确定性加密（key/nonce 由 `book_id` 派生）、`4 KiB~256 KiB` 自适应分片、`ManifestEnvelope`（`manifest_id = BLAKE3(canonical core)`）
- **统一配置（M3，开发中）**：CLI 与 WebUI 共用 `config.toml`，`run/upload/download/lookup/config` 子命令，不再重复输入大量参数

## 下载安装

从 [GitHub Releases](https://github.com/AncientTree/ArcaNet/releases) 下载对应平台的压缩包。产物命名格式为：

```text
arcanet-node-<版本>-<目标平台>.zip       # Windows
arcanet-node-<版本>-<目标平台>.tar.gz    # Linux
```

解压后目录包含可执行文件、`README.md`、`CHANGELOG.md`、`LICENSE-MIT` 与 `LICENSE-APACHE`。发布页同时提供 `SHA256SUMS.txt`。

> 注：已发布的 `v0.2.0-alpha` 使用旧的参数式 CLI 与随机加密格式；`master` 中的 M3 起改为统一配置子命令与确定性 Canonical 编码，不兼容 v0.2 数据。

## 快速开始（config 驱动）

以下示例中 `<...>` 为需要替换的占位符（公网 IP、`PeerId` 等）。配置文件默认位于：
Windows `%APPDATA%\ArcaNet\config.toml`，Linux `~/.config/arcanet/config.toml`；可用 `--config <PATH>` 指定其他路径。

CLI 临时参数 > 环境变量 > `config.toml` > 内置默认值。

### 1. 初始化配置

```powershell
.\arcanet-node.exe config init
.\arcanet-node.exe config set identity.data_dir "D:/arcanet-data"
.\arcanet-node.exe config show          # 查看当前配置
```

### 2. 启动中继 / 引导节点（公网 VPS，前台运行）

```bash
./arcanet-node config init
./arcanet-node config set identity.data_dir "/var/lib/arcanet-r1"
./arcanet-node config set network.mode relay
./arcanet-node config set network.public_ip <PUBLIC_IP>
./arcanet-node run
```

启动日志会输出 `Local PeerId` 与引导地址；请确保放行 **UDP 4001** 与 **TCP 4001**。

### 3. 启动对等节点（PC-A / PC-B，前台运行）

```powershell
.\arcanet-node.exe config set network.bootstraps '["/ip4/<RELAY1_IP>/udp/4001/quic-v1/p2p/<RELAY1_PEER_ID>", "/ip4/<RELAY2_IP>/udp/4001/quic-v1/p2p/<RELAY2_PEER_ID>"]'
.\arcanet-node.exe config set network.dial_peer <TARGET_PEER_ID>
.\arcanet-node.exe run
```

确认日志出现 `Listening on .../p2p-circuit/...` 与到目标节点的 `[Connected]`（DCUtR 后可能出现 `Type=DIRECT`）。

### 4. 上传 / 查询 / 下载（M3 CLI）

```powershell
# 配置上传目标节点（存储节点 = 本机 + 这些 targets）
.\arcanet-node.exe config set tasks.upload_targets '["<RELAY1_PEER_ID>", "<RELAY2_PEER_ID>", "<PC_B_PEER_ID>"]'

# 上传（一次性任务，完成后退出；manifest 自动保存到 <data_dir>/manifests/<book_id>.json，可另加 --manifest-out）
.\arcanet-node.exe upload D:\test\sample.bin --title "Sample" --author "ArcaNet"

# 按 md5 / aacid / book_id 在本地 manifest 库精确查询
.\arcanet-node.exe lookup md5:<32位md5>

# 下载并还原（manifest 路径可取自本地 manifests 目录或从上传方复制）
.\arcanet-node.exe download D:\arcanet-data\manifests\<book_id>.json --output D:\test\restored.bin
```

> 完整四节点联调步骤见 [`docs/M2-四节点分片传输调试文档.md`](docs/M2-四节点分片传输调试文档.md)（其中命令行示例为 v0.2.0-alpha 旧版参数式用法，改 config 后仅需把对应值写入 `config.toml` 并调用 `run/upload/download`）。

## 命令行与配置

| 命令 | 说明 |
| --- | --- |
| `arcanet-node config init [--force]` | 生成默认配置文件 |
| `arcanet-node config path` / `show` | 打印配置路径 / 当前配置 |
| `arcanet-node config get <key>` / `set <key> <value>` | 读写配置项 |
| `arcanet-node run` | 启动节点守护进程（读取 `network.mode`：`peer` / `relay`） |
| `arcanet-node upload <FILE> [--title T] [--author A] [--manifest-out P] [--target PEER]...` | 编码并分发文件，结束后退出 |
| `arcanet-node download <MANIFEST> --output <FILE>` | 拉取分片并还原，结束后退出 |
| `arcanet-node lookup <md5:...\|aacid:...\|book:...>` | 在本地 manifest 库精确查询 |
| `arcanet-node list [--missing-title] [--filter 文本] [--json]` | 列出本地 manifest 库中的书名/作者/size/md5/book_id（按标题排序；`--json` 输出 JSON Lines） |
| `arcanet-node import <PACK_DIR\|FILE> [--metadata <FILE_OR_DIR>]... [--max-file-size N] [--dry-run] [--share]` | 导入 ATor/AA `upload_files` 数据包到本地规范存储；`--metadata` 自动识别 `upload_files`/`upload_records`/`duxiu_records`（恢复标题/作者/原始路径并校验 md5）；`--share` 导入后立即联网按节点分散分片 |
| `arcanet-node rebalance [--dry-run] [--limit N]` | 将本地已有分片按 4 节点分散放置重新分配：推送不属于本机的分片并在确认后删除本地副本（本地只留约 1/4） |
| `arcanet-node diagnostics [--output <FILE>]` | 输出本机诊断 JSON（版本、PeerId、Vault/书目统计、志愿者署名配置；不含私钥），用于测试报告/日志导出 |
| `arcanet-node api` | 仅启动本地 HTTP/SSE API（`run` 模式也会自动启动；默认 `127.0.0.1:17420`，见 `api.bind`） |

常用配置项（完整见 `config show`）：

| 配置项 | 说明 |
| --- | --- |
| `identity.data_dir` | 数据目录（`identity.key`、`vault/`、`manifests/`） |
| `network.mode` | `peer` 或 `relay` |
| `network.port` / `network.quota_bytes` | 监听端口 / Vault 配额（默认 5 GiB） |
| `network.public_ip` | relay 模式公网 IPv4/IPv6/域名 |
| `network.bootstraps` | peer 模式引导/中继 Multiaddr 列表 |
| `network.dial_peer` | peer 模式经中继主动拨号目标 |
| `tasks.upload_targets` | 默认上传存储节点 PeerId 列表 |
| `tasks.manifest_dir` | 相对 `data_dir` 的 manifest 目录（默认 `manifests`） |
| `api.bind` / `ui.language` / `ui.theme` | 本地 API（未来 WebUI）与界面设置 |
| `volunteer.display_name` / `volunteer.consent_attribution` | 志愿者测试署名显示名（可化名）与署名同意开关 |
| `log.level` | 日志级别 |

`run/upload/download/lookup` 支持 `--data-dir`、`--port`、`--quota-bytes`、`--public-ip`、`--bootstrap`、`--dial-peer` 临时覆盖配置；`RUST_LOG` 可覆盖日志过滤。

## 从源码构建

需要 Rust **1.83 及以上**（[安装 rustup](https://rustup.rs)）。

```bash
git clone https://github.com/AncientTree/ArcaNet.git
cd ArcaNet
cargo build --release
```

产物位于 `target/release/arcanet-node`（Windows 下为 `arcanet-node.exe`）。

## 打包发布

仓库提供本地打包脚本，生成带目标平台三元组命名的压缩包与校验和（输出到 `dist/`）：

```powershell
.\scripts\package-windows.ps1          # 可加 -SkipBuild 跳过编译
```

```bash
./scripts/package.sh                   # Linux / WSL，可加 SKIP_BUILD=1
```

## 路线图

| 阶段 | 名称 | 内容 | 状态 |
| --- | --- | --- | --- |
| **M1** | 多点在线与内网穿透 | 中继、DCUtR、四节点联调 | ✅ 已发布 `v0.1.0-alpha` |
| **M2** | 分片存储与 P2P 传输 | 加密、RS 纠删码、Vault、分片上传下载 | ✅ 已发布 `v0.2.0-alpha` |
| **M3** | 统一配置 + 规范编码 v1 + 迁移导入 | `config.toml`、Canonical Profile v1、ATor 数据包 `import`、md5/aacid 精确查询下载 | 🚧 开发中 |
| **M4** | 托盘与 WebUI（先于索引） | Axum API/SSE、`rust-embed` 前端、托盘、设置页共用 config、精确查询下载、多语言 | 计划中 |
| **M5** | SQLite FTS5 索引与检索 | AAC 元数据导入、全文/别名检索、接入 UI/CLI | 计划中 |

## 项目结构

```text
ArcaNet/
├── apps/
│   ├── arcanet-node/          # 统一二进制入口（run/upload/download/lookup/list/import/rebalance/diagnostics/config）
│   ├── arcanet-gpui-spike/    # GPUI Kit 技术验证（非默认成员）
│   └── arcanet-desktop/       # GPUI 桌面端（开发中，非默认成员）
├── crates/
│   ├── arcanet-api/           # 本地 Axum HTTP/SSE API
│   ├── arcanet-config/        # CLI / daemon / WebUI 共用的 config.toml schema
│   ├── arcanet-core/          # 确定性加密、自适应 RS 纠删码、Canonical Manifest、PaymentProvider
│   ├── arcanet-storage/       # 本地分片仓库（5 GiB 配额、LRU、哈希分桶）
│   └── arcanet-p2p/           # libp2p 网络层（QUIC/TCP/Kademlia/Relay/DCUtR/分片协议）
├── docs/
│   ├── 后续策划-统一配置与迁移检索.md   # M3/M4/M5 策划
│   ├── M1-四节点联调调试文档.md
│   └── M2-四节点分片传输调试文档.md
├── scripts/                   # 打包脚本
├── 设计文档.md
├── CHANGELOG.md
└── Cargo.toml
```

## 文档

- [设计文档（SDD v0.1）](设计文档.md)
- [开发日志](docs/开发日志.md)
- [后续策划：统一配置、规范编码、迁移导入与检索](docs/后续策划-统一配置与迁移检索.md)
- [M1 四节点联调调试文档](docs/M1-四节点联调调试文档.md)
- [M2 四节点分片传输调试文档](docs/M2-四节点分片传输调试文档.md)
- [更新日志](CHANGELOG.md)

## 许可证

本项目采用双许可，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)
