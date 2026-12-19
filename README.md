# ArcaNet

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)
[![Rust](https://img.shields.io/badge/rust-1.83%2B-orange.svg)](https://www.rust-lang.org)
[![Release](https://img.shields.io/github/v/release/AncientTree/ArcaNet?include_prereleases&label=release)](https://github.com/AncientTree/ArcaNet/releases)

ArcaNet 是一个基于 Rust 与 libp2p 的去中心化分布式存储网络。它以一个纯守护进程二进制运行，同时支持公网 VPS 中继节点与家用宽带对等节点，通过 Circuit Relay v2 + DCUtR 实现跨 NAT 的节点互联。

> **当前状态**：已发布 `v0.1.0-alpha`（里程碑 **M1：多点在线与内网穿透**）；仓库中已完成 **M2：分片存储与 P2P 传输**（待发新版本），检索（M3）与 WebUI（M4）计划中，详见[路线图](#路线图)。

## 特性

已实现：

- **持久化身份**：Ed25519 密钥保存在 `<data-dir>/identity.key`，重启后 `PeerId` 不变
- **双传输栈**：QUIC v1（UDP 4001）优先，TCP + Noise + Yamux（TCP 4001）备选
- **节点发现**：Kademlia DHT（`/arcanet/kad/0.1.0`）+ Identify + Ping + AutoNAT
- **内网穿透**：Circuit Relay v2 中继预约与中继连接，连接建立后由 DCUtR 自动打洞升级为 UDP 直连
- **自动恢复**：15 秒周期重试中继拨号、中继预约与目标节点拨号，网络恢复后无需重启进程
- **单一二进制**：`--mode relay`（公网 VPS）与 `--mode peer`（家用 PC）共用 `arcanet-node`
- **文件加密与纠删码（M2）**：AES-256-GCM 整文件加密 + BLAKE3 寻址 + RS(2,2) 纠删码（4 MiB 条带 → 4 个 2 MiB 分片），Manifest JSON 描述
- **本地分片仓库（M2）**：默认 5 GiB 配额，内容寻址 `vault/<id[0..2]>/<chunk_id>`，LRU 淘汰与哈希校验
- **分片 P2P 传输（M2）**：`/arcanet/chunk/0.1.0`（CBOR）分片推送与拉取；上传按节点轮询分发，下载自动容忍最多 2 个节点离线（任意 K 片重建）

## 下载安装

从 [GitHub Releases](https://github.com/AncientTree/ArcaNet/releases) 下载对应平台的压缩包。产物命名格式为：

```text
arcanet-node-<版本>-<目标平台>.zip       # Windows
arcanet-node-<版本>-<目标平台>.tar.gz    # Linux
```

解压后目录包含可执行文件、`README.md`、`LICENSE-MIT` 与 `LICENSE-APACHE`。

发布页同时提供 `SHA256SUMS.txt`，下载后可校验完整性：

```powershell
# Windows PowerShell
Get-FileHash .\arcanet-node-0.1.0-alpha-x86_64-pc-windows-msvc.zip -Algorithm SHA256
```

```bash
# Linux
sha256sum -c SHA256SUMS.txt
```

## 快速开始

以下示例中 `<...>` 为需要替换的占位符（公网 IP、`PeerId` 等），请勿直接复制占位符。

### 1. 启动中继 / 引导节点（公网 VPS）

```bash
./arcanet-node --mode relay --port 4001 --public-ip <PUBLIC_IP> --data-dir /var/lib/arcanet
```

启动日志会输出本地 `Local PeerId` 以及可用的引导地址：

```text
Local PeerId: 12D3KooW...
Bootstrap Addr (QUIC): /ip4/<PUBLIC_IP>/udp/4001/quic-v1/p2p/<RELAY_PEER_ID>
Bootstrap Addr (TCP):  /ip4/<PUBLIC_IP>/tcp/4001/p2p/<RELAY_PEER_ID>
```

请确保防火墙 / 安全组同时放行 **UDP 4001** 与 **TCP 4001**。

### 2. 启动家用宽带节点（PC-A）

```powershell
.\arcanet-node.exe --mode peer --port 4001 --data-dir D:\arcanet-data `
  --bootstrap /ip4/<PUBLIC_IP>/udp/4001/quic-v1/p2p/<RELAY_PEER_ID>
```

确认日志出现 `Listening on .../p2p-circuit/...`，表示中继预约成功。

### 3. 启动第二个对等节点并连接 PC-A（PC-B）

```powershell
.\arcanet-node.exe --mode peer --port 4001 --data-dir D:\arcanet-data `
  --bootstrap /ip4/<PUBLIC_IP>/udp/4001/quic-v1/p2p/<RELAY_PEER_ID> `
  --dial-peer <PC_A_PEER_ID>
```

连接建立后应依次看到 `Type=RELAY`、`[DCUtR Hole-Punching] ... Ok(...)`、`Type=DIRECT` 以及 `[Ping]` 延迟日志。

> 完整的四节点联调拓扑、预期日志与踩坑排查见 [`docs/M1-四节点联调调试文档.md`](docs/M1-四节点联调调试文档.md)。

### 4. 分片上传与下载（M2）

在 peer 模式上追加 `--upload` / `--download` 任务（以 PC-A 上传到 4 个节点为例）：

```powershell
# PC-A：编码并分发到 本机 + 3 个 --target 节点
.\arcanet-node.exe --mode peer --port 4001 --data-dir D:\arcanet-data `
  --bootstrap /ip4/<RELAY1_IP>/udp/4001/quic-v1/p2p/<RELAY1_PEER_ID> `
  --bootstrap /ip4/<RELAY2_IP>/udp/4001/quic-v1/p2p/<RELAY2_PEER_ID> `
  --dial-peer <PC_B_PEER_ID> `
  --upload D:\test\sample.bin --manifest-out D:\test\sample.manifest.json `
  --target <RELAY1_PEER_ID> --target <RELAY2_PEER_ID> --target <PC_B_PEER_ID>

# PC-B（已复制 manifest）：拉取分片并还原
.\arcanet-node.exe --mode peer --port 4001 --data-dir D:\arcanet-data `
  --bootstrap /ip4/<RELAY1_IP>/udp/4001/quic-v1/p2p/<RELAY1_PEER_ID> `
  --bootstrap /ip4/<RELAY2_IP>/udp/4001/quic-v1/p2p/<RELAY2_PEER_ID> `
  --dial-peer <PC_A_PEER_ID> `
  --download D:\test\sample.manifest.json --output D:\test\restored.bin --exit-after-task
```

> ⚠️ manifest 包含解密密钥，请通过可信方式从上传方复制到下载方。
> 完整的四节点分片联调、分片分布核对、停 2 节点恢复验证与排查见
> [`docs/M2-四节点分片传输调试文档.md`](docs/M2-四节点分片传输调试文档.md)。

## 命令行参数

| 参数 | 取值 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--mode` | `relay` \| `peer` | `peer` | 运行模式：公网中继/引导节点或家用对等节点 |
| `--port` | `u16` | `4001` | 同时监听 UDP/QUIC 与 TCP 端口 |
| `--data-dir` | 路径 | `./arcanet-data` | 数据目录（保存 `identity.key` 与 `vault/`），建议使用绝对路径 |
| `--quota-bytes` | `u64` | `5368709120` | 本地分片仓库配额（字节），默认 5 GiB |
| `--public-ip` | IPv4 / IPv6 / 域名 | 无 | 仅 relay 模式：声明公网地址并打印引导地址（域名通告为 `/dns4/<域名>`） |
| `--bootstrap` | Multiaddr | 无 | 仅 peer 模式：引导/中继节点地址（支持 `/dns4/<域名>/udp/4001/quic-v1/p2p/<PeerId>`），可重复传入 |
| `--dial-peer` | PeerId | 无 | 仅 peer 模式：经首个中继主动拨号的目标节点 |
| `--upload` | 文件路径 | 无 | 仅 peer 模式：启动后执行一次上传分发任务 |
| `--title` / `--author` | 字符串 | 文件名 / 空 | 写入 manifest 的标题与作者 |
| `--manifest-out` | 路径 | `<FILE>.manifest.json` | 上传完成后 manifest 输出路径 |
| `--target` | PeerId | 无 | 上传目标存储节点，可重复；本机始终作为存储节点之一 |
| `--download` | manifest 路径 | 无 | 仅 peer 模式：下载并还原文件 |
| `--output` | 文件路径 | 无 | 配合 `--download` 的输出文件路径 |
| `--exit-after-task` | 开关 | 关 | 上传/下载任务结束（成功或失败）后退出进程 |
| `-V`, `--version` | — | — | 打印版本号 |
| `-h`, `--help` | — | — | 打印帮助 |

日志级别可通过 `RUST_LOG` 环境变量调整，例如：

```bash
RUST_LOG=info,arcanet_p2p=debug ./arcanet-node --mode peer --bootstrap <ADDR>
```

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
# Windows PowerShell
.\scripts\package-windows.ps1          # 可加 -SkipBuild 跳过编译
```

```bash
# Linux / WSL
./scripts/package.sh                   # 可加 SKIP_BUILD=1 跳过编译
```

发布步骤：

```bash
git tag v0.1.0-alpha
git push origin master --tags
# 在 GitHub Releases 页面上传 dist/ 下的压缩包与 SHA256SUMS.txt
```

## 路线图

| 阶段 | 名称 | 验收标准 | 状态 |
| --- | --- | --- | --- |
| **M1** | 多点在线与内网穿透 | 四节点测试网：两台 VPS 固定 PeerId 启动中继；两台 PC 经中继互相发现并触发 DCUtR 打洞；支持 Ping 测速 | ✅ 已完成 |
| **M2** | 分片存储与 P2P 传输 | `encode_book` / `decode_book`（AES-256-GCM + RS(2,2)）与 5 GiB 本地分片仓库；跨节点分片推送与拉取校验 | ✅ 已完成（待发版） |
| M3 | FTS5 检索与整书闭环 | 导入三册《资治通鉴》PDF；关键词检索并一键还原；任意关闭 2 个节点仍可完整下载 | 计划中 |
| M4 | 托盘与 VS Code WebUI | 系统托盘、`rust-embed` 内嵌前端、i18n 多语言切换，完成 v0.1-alpha 完整体 | 计划中 |

## 项目结构

```text
ArcaNet/
├── apps/
│   └── arcanet-node/          # 统一二进制入口（relay / peer 模式）
├── crates/
│   ├── arcanet-core/          # AES-256-GCM 加密、RS(2,2) 纠删码、Manifest、PaymentProvider
│   ├── arcanet-storage/       # 本地分片仓库（5 GiB 配额、LRU、哈希分桶）
│   └── arcanet-p2p/           # libp2p 网络层（QUIC/TCP/Kademlia/Relay/DCUtR/分片协议）
├── docs/
│   ├── M1-四节点联调调试文档.md       # 四节点联调与排查指南
│   └── M2-四节点分片传输调试文档.md   # 分片上传/下载、容错验证与排查指南
├── scripts/
│   ├── package-windows.ps1    # Windows 打包脚本
│   └── package.sh             # Linux / WSL 打包脚本
├── 设计文档.md                 # 软件设计文档（SDD v0.1）
├── CHANGELOG.md
└── Cargo.toml                 # Cargo Workspace 配置
```

后续里程碑将新增 `arcanet-index`、`arcanet-api`、`arcanet-ledger`（v1.0）等 crate。

## 文档

- [设计文档（SDD v0.1）](设计文档.md)
- [M1 四节点联调调试文档](docs/M1-四节点联调调试文档.md)
- [M2 四节点分片传输调试文档](docs/M2-四节点分片传输调试文档.md)
- [更新日志](CHANGELOG.md)

## 许可证

本项目采用双许可，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)
