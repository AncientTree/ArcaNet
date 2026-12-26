# ArcaNet

[English](README.md) | **简体中文**

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)
[![Rust](https://img.shields.io/badge/rust-1.93%2B-orange.svg)](https://www.rust-lang.org)
[![Release](https://img.shields.io/github/v/release/AncientTree/ArcaNet?include_prereleases&label=release)](https://github.com/AncientTree/ArcaNet/releases)

> **不要销毁知识**
>
> 著作、论文和文章的写就，依靠的是全球纳税人的资助、作者家人的支持和作者个人的努力。知识属于所有人，不可因少部分人的特殊利益而销毁。


## 关于 ArcaNet

ArcaNet 是一个基于 Rust 与 libp2p 的去中心化分布式存储网络。它由节点守护进程（`arcanet-node`）与 GPUI 桌面端（`arcanet-desktop`）组成，支持公网 VPS 中继节点与家用宽带对等节点，通过 Circuit Relay v2 + DCUtR 实现跨 NAT 的节点互联。

> **当前状态**：`v0.2.0-alpha` 为早期 M1/M2 发布版；当前 `master`（`0.3.10-alpha`）已实现 M3（统一 `config.toml`、Canonical 编码 v1、ATor/AA 数据包 `import`、`migrate` 迁移、**MD5 能力寻址下载**、中继/存储职责分离与 daemon 任务 API）、M4 桌面端（GPUI Kit：Dashboard、本地书目、下载、上传/分享含数据包导入、网络维护、Arca Credit、设置、诊断，以及系统托盘/单实例/开机自启）与 **Arca Credit (ARC)** 测试网账本。原 M5 内置全局检索已**取消**，改为外部检索工具（如 Swarmholler）桥接。详见[路线图](#路线图)与 [`docs/后续策划-统一配置与迁移检索.md`](docs/后续策划-统一配置与迁移检索.md)。

## 特性

已实现：

- **持久化身份**：Ed25519 密钥保存在 `<data-dir>/identity.key`，重启后 `PeerId` 不变
- **双传输栈**：QUIC v1（UDP 61216）优先，TCP + Noise + Yamux（TCP 61216）备选
- **节点发现**：Kademlia DHT（`/arcanet/kad/0.1.0`）+ Identify + Ping + AutoNAT
- **内网穿透**：Circuit Relay v2 中继预约与中继连接，DCUtR 自动打洞升级为 UDP 直连
- **自动恢复**：15 秒周期重试中继拨号、预约与目标节点拨号
- **域名支持**：`--bootstrap` 支持 `/dns4/<域名>/...` multiaddr，`--public-ip` 支持 IPv4/IPv6/域名
- **本地分片仓库**：默认 5 GiB 配额（最小 1 GiB），内容寻址 `vault/<id[0..2]>/<chunk_id>`，紧凑 `.stats.json` 与分桶 `.index` 支持 O(1) 统计、LRU 淘汰与哈希校验
- **分片 P2P 传输**：`/arcanet/chunk/0.1.0`（CBOR，16 MiB 帧上限）；按条带 K 片重组，容忍任意 2 节点离线
- **中继/存储职责分离**：relay 仅负责 P2P 发现、中继、记录见过的 PeerId（`seen_peers.json`，上限 4096 条）以及可选测试网账本协调，不创建/不写入 Vault 与 manifest_blobs，并拒绝 `Put`/`PutManifest`；peer 通过 Identify 的 agent version 识别中继，上传/下载/Rebalance 均排除中继
- **公网节点自动发现**：Identify 在公网连接下只采纳公网监听地址（过滤 `127.0.0.1`/私网地址）；Provider 公告按队列限速（最多 8 个并发），避免启动时大量 `start_providing` 打满中继 Kademlia 入站子流；两个 peer 配置相同 bootstraps 即可自动互相发现，`dial_peer` 仅作可选加速
- **Canonical 编码 v1（M3）**：确定性加密（key/nonce 由 `book_id` 派生）、`4 KiB~256 KiB` 自适应分片、`ManifestEnvelope`（`manifest_id = BLAKE3(canonical core)`）
- **统一配置（M3）**：CLI、daemon 与桌面端共用 `config.toml`，`run/upload/download/lookup/list/import/rebalance/migrate/ledger/config` 子命令，不再重复输入大量参数
- **MD5 能力寻址（M3）**：上传/导入时生成并复制加密 Manifest（`AMF1` blob，密钥由 MD5 离线派生），存储节点只见 lookup_key 与密文；`download <32位md5 | md5:<32hex>>` 通过 peers/DHT provider 取回并解密 Manifest 后拉取分片，最后校验文件 MD5
- **元数据扩展**：`BookMetadata.duxiu_ssid` 可选读秀 SS 号（导入回填）、`format` 与 `original_filename`，支持 `lookup duxiu:<ssid>`、`list --json` 与桌面书目过滤
- **Arca Credit (ARC) 测试网账本**：`/arcanet/ledger/0.1.0` 中继协调整数账本，支持 Faucet、在线抽奖、流式 `InventoryBatch` 存储奖励与挑战自动续期、Ed25519 验签下载托管结算（`BuyerChunkAck`）、导入双轨奖励与 150 期 vesting、合法 Manifest 自动登记、转账、签名检查点与账户变动历史
- **常驻节点与本地 API**：`arcanet-node run` 启动本地 Axum API（默认 `127.0.0.1:17420`）与任务通道（relay 模式同样绑定本地 API 供账本查询）；`GET /api/v1/status` 返回实时 `daemon` 状态，`POST /api/v1/tasks/{download,upload,import,rebalance}` 向运行中的节点提交任务，`/api/v1/events` 每秒推送状态
- **GPUI 桌面端（M4）**：打开 GUI 自动启动并托管常驻 `arcanet-node run`（或附着已运行的 CLI 节点），关闭 GUI/停止按钮时停止托管节点；支持系统托盘常驻、单实例唤醒与开机自启；包含 Dashboard、分页本地书目、下载、上传/分享（含 ATor/AA 数据包导入）、网络维护、Arca Credit、设置与诊断日志

## 下载安装

从 [GitHub Releases](https://github.com/AncientTree/ArcaNet/releases) 下载对应平台的压缩包。产物命名格式为：

```text
arcanet-<版本>-<目标平台>.zip      # Windows（桌面端 + node，一个压缩包）
arcanet-<版本>-<目标平台>.tar.gz   # Linux（节点 CLI/daemon，一个压缩包）
arcanet-<版本>-<目标平台>.tar.gz   # macOS（ArcaNet.app，内含桌面端 + node，一个压缩包）
```

`<目标平台>` 使用 Rust 目标三元组，例如 `x86_64-pc-windows-msvc`、`x86_64-unknown-linux-gnu`、`aarch64-apple-darwin`。每个平台只需下载一个压缩包；解压后目录包含可执行文件、`README.md`、`CHANGELOG.md`、`LICENSE-MIT` 与 `LICENSE-APACHE`。发布页同时为每个压缩包提供对应的 `.sha256` 校验文件。

> 注：已发布的 `v0.2.0-alpha` 使用旧的参数式 CLI 与随机加密格式；`master` 中的 M3 起改为统一配置子命令与确定性 Canonical 编码，不兼容 v0.2 数据。

## 快速开始（config 驱动）

以下示例中 `<...>` 为需要替换的占位符（公网 IP、`PeerId` 等）。配置文件默认位于：
Windows `%APPDATA%\ArcaNet\config.toml`，macOS `~/Library/Application Support/ArcaNet/config.toml`，Linux `~/.config/arcanet/config.toml`；可用 `--config <PATH>` 指定其他路径。默认数据目录在 Windows/Linux 为当前目录下的 `./arcanet-data`，macOS 为 `~/Library/Application Support/ArcaNet/arcanet-data`。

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

中继启动日志会输出 `Local PeerId` 与引导地址，并明确提示“仅中继/发现模式，不存储书籍分片或 Manifest”。中继磁盘只保留 `identity.key` 与 `seen_peers.json`；旧版本遗留的 `vault/`、`manifest_blobs/` 可手动删除。请确保放行 **UDP 61216** 与 **TCP 61216**。

### 3. 启动对等节点（PC-A / PC-B，前台运行）

```powershell
# PowerShell 5 会吞掉传给 exe 的双引号，数组值里的双引号需用反引号 ` 转义
.\arcanet-node.exe config set network.bootstraps "[\`"/ip4/<RELAY1_IP>/udp/61216/quic-v1/p2p/<RELAY1_PEER_ID>\`", \`"/ip4/<RELAY2_IP>/udp/61216/quic-v1/p2p/<RELAY2_PEER_ID>\`"]"
# 可选：手动指定一个加速直连的目标；不配置也会通过 relay + Kademlia 自动发现
.\arcanet-node.exe config set network.dial_peer <TARGET_PEER_ID>
.\arcanet-node.exe run
```

确认日志出现 `Listening on .../p2p-circuit/...` 与到中继/其他 peer 的 `[Connected]`（DCUtR 后可能出现 `Type=DIRECT`）。两个 peer 只需配置相同 bootstraps 并同时在线，不需要 `dial_peer` 即可自动发现。

### 4. 上传 / 查询 / 下载（M3 CLI）

```powershell
# 配置上传目标节点（存储节点 = 本机 + 这些 targets；只能填普通 peer，不能填中继 VPS）
.\arcanet-node.exe config set tasks.upload_targets "[\`"<PC_B_PEER_ID>\`", \`"<PC_C_PEER_ID>\`", \`"<PC_D_PEER_ID>\`"]"

# 上传（一次性任务，完成后退出；manifest 自动保存到 <data_dir>/manifests/<book_id>.json，可另加 --manifest-out）
.\arcanet-node.exe upload D:\test\sample.bin --title "Sample" --author "ArcaNet"

# 按 md5 / aacid / book_id 在本地 manifest 库精确查询
.\arcanet-node.exe lookup md5:<32位md5>

# 只凭 MD5 从网络自动获取加密 Manifest 并下载（无需手工传 manifest 文件）
# 也接受不带前缀的 32 位 MD5
.\arcanet-node.exe download <32位md5 | md5:<32hex>> --output D:\test\restored.bin

# 也可以继续直接按 manifest 文件下载
.\arcanet-node.exe download D:\arcanet-data\manifests\<book_id>.json --output D:\test\restored.bin
```

### 配合 Swarmholler 等外部检索工具

ArcaNet 不再内置书名/作者全局检索。使用 [Swarmholler](https://github.com/emberian/swarmholler) 等外部目录搜索后，
只需要结果 JSON 中的 `md5` 字段（32 位十六进制）：

```powershell
# 在 Swarmholler 中搜索并拿到带 md5 的结果（没有 md5 的结果无法直接走此路径）
.\swarmholler --json --title "..."   # 取结果里的 "md5"

# 交给 ArcaNet；仅当该确切文件已被导入 ArcaNet 且节点在线时才能成功
.\arcanet-node.exe download md5:<结果中的 md5> --output D:\test\book.pdf
```

注意：

- MD5 标识**具体文件字节**，不是跨库书号；同书不同扫描/格式/打包方式的 MD5 不同。没有通用书号能同时覆盖国外库与读秀库。
- Swarmholler 的 `md5_reported`、`md5_candidates` / `sha*_candidates`、`source_id`、`btih` 等不是 ArcaNet 的 Manifest 键，桥接时只取确认的 `md5`。
- 上传/导入后的节点会自动发布并复制加密 Manifest；已有本地库的节点升级后重启会自动生成并公告本地 Manifest，运行一次 `rebalance` 可把 Manifest 一并复制到其他存储节点。

> 完整四节点联调步骤见 [`docs/M2-四节点分片传输调试文档.md`](docs/M2-四节点分片传输调试文档.md)（其中命令行示例为 v0.2.0-alpha 旧版参数式用法，改 config 后仅需把对应值写入 `config.toml` 并调用 `run/upload/download`）。

## 桌面端（GPUI Kit）

构建与运行：

```powershell
cargo build --release -p arcanet-desktop
.\target\release\arcanet-desktop.exe
```

macOS 使用同一份代码构建（Xcode Command Line Tools + Rust），`scripts/package-macos.sh` 可打包为 `ArcaNet.app`；Windows 与 macOS 的“选择文件夹…”按钮均为系统原生文件夹选择器，Linux 暂未实现该按钮（可手动输入路径）。

桌面端与 `arcanet-node` 共用同一份 `config.toml`、数据目录与 `identity.key`。打开 GUI 时：

- 如果本机没有已运行的节点，GUI 会自动启动并托管 `arcanet-node run`（常驻、同一 PeerId）；关闭 GUI/停止按钮会停止它；
- 如果 CLI 已经运行了节点，GUI 自动附着，不重复启动；
- 两个只打开 GUI 的用户都连接相同 bootstrap 后，会常驻在线并通过中继/Kademlia 互相发现；Dashboard 显示节点状态、已连接中继/普通 peer、RTT、在线普通 peer 数；
- 下载、上传、数据包导入与 Rebalance 通过运行中节点的本地 API 任务通道执行（`127.0.0.1:17420/api/v1/tasks/*`），不再启动第二个同身份节点；
- 中继不存储书籍数据；分发上传（非仅本地导入）与 Rebalance 仍需本机 + 3 个在线普通 peer（共 4 个存储节点），Dashboard 会用“存储节点（含本机）：N / 4”提示；仅本地导入单文件或数据包在单节点即可完成。

当前页面：

- **Dashboard**：本地书目/Vault 用量/元数据完整度/加密 Manifest 统计；节点运行状态（GUI 托管 / 附着 CLI）、PeerId（可复制）、实时已连接中继/普通 peer 与 RTT、存储节点 N/4 提示；启动/停止节点与刷新状态
- **本地书目**：支持分页（25 本/页），以**原始上传文件名**为第一列（主字段），依次展示格式、大小、书名、作者、MD5；书名/作者作为次级信息，优先使用 `metadata.original_filename`（无则回退到来源路径 basename / 书名），支持按文件名/书名/作者/格式/MD5/duxiu_ssid/book_id 实时过滤
- **获取 / 下载**：输入 `md5:<32hex>` 或 manifest 路径，输出路径可留空（默认 `<data_dir>/downloads/`）
- **上传 / 分享**：用“选择文件…”按钮通过系统文件选择器选择文件（支持多选，逐个处理；已选路径是可选中复制的只读输入框，也可点“复制路径”）。对任意文件提供两种操作：“仅导入到本机（不分发）”单节点即可把全部分片与 Manifest 存入本机 Vault/书目并公告本地 provider，无需其他节点在线；“上传并分发（需 4 个存储节点）”按 Canonical 编码分散到本机与在线普通 peer 并发布加密 Manifest。另有 **导入 ATor/Anna's Archive 数据包**（可选 metadata 路径恢复标题/作者/duxiu_ssid，同样支持仅本地导入或导入后 Rebalance 分发）
- **网络维护**：Rebalance 预览 / 执行（配合 Rebalance 复制加密 Manifest；中继不存储数据）
- **Arca Credit**：拆分“账户概览 / 变动历史”双子视图，展示 ARC 余额、在线分钟、可折叠账本校验详情、单次测试网 Faucet 领取与 ARC 转账
- **设置**：编辑并保存 `config.toml` 中的数据目录、存储配额（≥1 GiB）、单文件体积上限（`tasks.max_file_size_mb`）、网络模式/端口、志愿者署名（开关 + 当前状态文字）、界面语言、关闭最小化到托盘、开机自启、账本开关与日志级别；**引导地址（Multiaddr）与上传目标（PeerId）使用标签输入**：输入后下方出现“待添加”候选，按 Enter 或点击“添加”即录入为标签（支持粘贴多个逗号/换行分隔项），可点击 × 删除；保存时自动写成 TOML 数组，无需手输逗号/引号。修改数据目录/端口/引导地址后需重启节点生效
- **诊断 / 日志**：显示配置与数据目录，通过 daemon API 获取诊断 JSON 到日志区

### 本地 API 与任务

`arcanet-node run` 自动启动本地 API（默认 `127.0.0.1:17420`；peer 模式提供完整状态/书目/任务接口，relay 模式提供状态/诊断/账本查询）：

- `GET /api/v1/status`：配置/书目/Vault 统计，以及 `daemon` 实时字段（`running`、`peer_id`、`connected_peers` 含 `is_relay`/`rtt_ms`、`online_peers`、`online_relays`、`current_task`、`last_result`、`task_progress`）
- `GET /api/v1/events`：SSE，每秒推送上述状态
- `POST /api/v1/tasks/download`：`{ "alias": "md5:<hex> | <manifest路径>", "output"?: "..." }`
- `POST /api/v1/tasks/upload`：`{ "files": ["..."], "title"?: "...", "author"?: "...", "local_only"?: bool }`（也兼容单文件 `"file": "..."`；多文件逐个上传）
- `POST /api/v1/tasks/import`：`{ "path": "数据包目录或文件", "metadata"?: ["..."], "max_file_size"?: 字节, "limit"?: N, "dry_run"?: bool, "share"?: bool }`（`share=false` 仅本地导入，单节点可用；`true` 导入后 Rebalance 分发）
- `POST /api/v1/tasks/rebalance`：`{ "dry_run"?: bool }`
- `GET /api/v1/library`、`GET /api/v1/lookup`、`GET /api/v1/diagnostics`、`GET/PUT /api/v1/config`
- `GET /api/v1/ledger/account`、`POST /api/v1/ledger/faucet`、`GET /api/v1/ledger/checkpoint`、`GET /api/v1/ledger/history`、`POST /api/v1/ledger/transfer`、`POST /api/v1/ledger/reset`

同一时间只执行一个 daemon 任务，重复提交返回 `409`。桌面端与运行中的节点共用同一 `identity.key`。

## 命令行与配置

| 命令 | 说明 |
| --- | --- |
| `arcanet-node config init [--force]` | 生成默认配置文件 |
| `arcanet-node config path` / `show` | 打印配置路径 / 当前配置 |
| `arcanet-node config get <key>` / `set <key> <value>` | 读写配置项 |
| `arcanet-node run` | 启动节点守护进程（读取 `network.mode`：`peer` / `relay`）；peer 模式同时启动本地 API 与任务通道；relay 模式不存书 |
| `arcanet-node upload <FILE> [--title T] [--author A] [--manifest-out P] [--target PEER]...` | 编码并分发文件，结束后退出 |
| `arcanet-node download <MANIFEST\|32位MD5\|md5:HEX> --output <FILE>` | 按 manifest 文件或文件 MD5（经网络解析加密 Manifest）拉取分片并还原，结束后退出 |
| `arcanet-node lookup <md5:...\|aacid:...\|duxiu:...\|book:...>` | 在本地 manifest 库精确查询（`duxiu:<ssid>` 查询可选读秀 SS 号） |
| `arcanet-node list [--missing-title] [--filter 文本] [--json]` | 列出本地 manifest 库中的书名/作者/size/md5/book_id/duxiu_ssid（按标题排序；`--json` 输出 JSON Lines） |
| `arcanet-node import <PACK_DIR\|FILE> [--metadata <FILE_OR_DIR>]... [--max-file-size N] [--dry-run] [--share] [--md5-cache FILE]` | 导入 ATor/AA `upload_files` 数据包到本地规范存储；`--metadata` 自动识别 `upload_files`/`upload_records`/`duxiu_records`（恢复标题/作者/原始路径并校验 md5）；`--share` 导入后立即联网按节点分散分片 |
| `arcanet-node migrate --to <DIR> [--from DIR] [--keep-source] [--dry-run]` | 迁移数据目录（临时目录复制 + 逐文件校验 + 更新 `identity.data_dir` + 清理旧目录） |
| `arcanet-node ledger <account\|faucet\|checkpoint\|history\|transfer\|reset\|build-catalog\|export-manifests>` | 查询/领取/转账 Arca Credit 测试网账本、校验检查点或生成目录/白名单 |
| `arcanet-node probe [--wait 5]` | 使用与节点相同的 `identity.key` 连接引导/中继节点，输出在线状态与 RTT JSON 后退出；若配置端口已被运行中的节点占用则返回 `{"skipped":"port_in_use"}` 并跳过探测（无 GUI 时的诊断工具，Dashboard 不再使用） |
| `arcanet-node rebalance [--dry-run] [--limit N]` | 将本地已有分片按 4 节点分散放置重新分配：推送不属于本机的分片并在确认后删除本地副本（本地只留约 1/4） |
| `arcanet-node diagnostics [--output <FILE>]` | 输出本机诊断 JSON（版本、PeerId、Vault/书目统计、志愿者署名配置；不含私钥），用于测试报告/日志导出 |
| `arcanet-node api` | 仅启动本地 HTTP/SSE API（`run` 模式也会自动启动；默认 `127.0.0.1:17420`，见 `api.bind`） |

常用配置项（完整见 `config show`）：

| 配置项 | 说明 |
| --- | --- |
| `identity.data_dir` | 数据目录（`identity.key`、`vault/`、`manifests/`） |
| `network.mode` | `peer` 或 `relay` |
| `network.port` / `network.quota_bytes` | 监听端口 / Vault 配额（默认 5 GiB，最小 1 GiB；relay 模式不存书，磁盘只放 identity.key 与 seen_peers.json） |
| `network.public_ip` | relay 模式公网 IPv4/IPv6/域名 |
| `network.bootstraps` | peer 模式引导/中继 Multiaddr 列表 |
| `network.dial_peer` | 可选的直连加速目标；不设置时通过 bootstraps + Kademlia 自动发现其他 peer |
| `tasks.upload_targets` | 默认上传存储节点 PeerId 列表（仅普通 peer；中继节点会被自动排除并拒绝存储请求） |
| `tasks.manifest_dir` | 相对 `data_dir` 的 manifest 目录（默认 `manifests`） |
| `tasks.max_file_size_mb` | 桌面端/API 单文件体积上限（MiB，`0` 表示不限制） |
| `api.bind` / `ui.language` / `ui.theme` / `ui.close_to_tray` | 本地 daemon API 监听地址与桌面端界面/托盘设置 |
| `system.auto_start` | 开机静默自启并最小化到托盘 |
| `ledger.enabled` / `ledger.*` | Arca Credit 测试网账本开关（`faucet_claimed`、抽奖间隔、限额等） |
| `volunteer.display_name` / `volunteer.consent_attribution` | 志愿者测试署名显示名（可化名）与署名同意开关 |
| `log.level` | 日志级别 |

`run/upload/download/lookup` 支持 `--data-dir`、`--port`、`--quota-bytes`、`--public-ip`、`--bootstrap`、`--dial-peer` 临时覆盖配置；`RUST_LOG` 可覆盖日志过滤。

## 从源码构建

需要 Rust **1.93 及以上**（[安装 rustup](https://rustup.rs)）。

```bash
git clone https://github.com/AncientTree/ArcaNet.git
cd ArcaNet
cargo build --release -p arcanet-node -p arcanet-desktop
```

产物位于 `target/release/arcanet-node` 与 `target/release/arcanet-desktop`（Windows 下为 `.exe`）。桌面端需要与 `arcanet-node` 放在同一目录（或设置 `ARCANET_NODE_BIN`）。

### macOS

需要先安装 Xcode Command Line Tools（`xcode-select --install`，GPUI 依赖系统框架）与 Rust 1.93+。然后：

```bash
cargo build --release -p arcanet-node -p arcanet-desktop
open target/release/arcanet-desktop    # 或直接运行 ./target/release/arcanet-desktop
```

- Apple Silicon 与 Intel 分别在对应机器上原生构建（产物三元组为 `aarch64-apple-darwin` / `x86_64-apple-darwin`）。
- 桌面端会自动托管同目录下的 `arcanet-node`；从 Finder 直接启动二进制时请确保两者在同一目录，或使用打包脚本生成的 `ArcaNet.app`（两个二进制都在 `Contents/MacOS/`）。
- macOS 默认配置与数据位于 `~/Library/Application Support/ArcaNet/`；设置页“选择文件夹…”会调用系统文件夹选择器并在所选目录创建 `arcanet-data`。
- 未签名/未公证的 `.app` 首次打开可能被 Gatekeeper 拦截：右键 `ArcaNet.app` →“打开”，或执行 `xattr -dr com.apple.quarantine ArcaNet.app`。
- 如系统防火墙弹出入站提示，请允许 `arcanet-node` 接收连接（TCP/UDP 61216，或你配置的 `network.port`）。

## 打包发布

仓库提供本地打包脚本，生成带目标平台三元组命名的压缩包与校验和（输出到 `dist/`）：

```powershell
.\scripts\package-windows.ps1          # 可加 -SkipBuild 跳过编译
```

Windows 脚本为每个平台只产出一个压缩包：

- `dist/arcanet-<version>-<target>.zip`：桌面端 + 同目录节点二进制（GUI 托管常驻节点依赖同目录 node）

```bash
./scripts/package.sh                   # Linux / WSL，可加 SKIP_BUILD=1
```

Linux 脚本产出 `dist/arcanet-<version>-<triple>.tar.gz`（节点 CLI/daemon 与文档）。

macOS 宿主使用：

```bash
chmod +x scripts/package-macos.sh
./scripts/package-macos.sh             # 可加 SKIP_BUILD=1
```

macOS 脚本产出 `dist/arcanet-<version>-<triple>.tar.gz`，内含 `ArcaNet.app`（桌面端与同目录 `arcanet-node`，并尝试 ad-hoc `codesign`）及文档。

## 路线图

| 阶段 | 名称 | 内容 | 状态 |
| --- | --- | --- | --- |
| **M1** | 多点在线与内网穿透 | 中继、DCUtR、四节点联调 | ✅ 已发布 `v0.1.0-alpha` |
| **M2** | 分片存储与 P2P 传输 | 加密、RS 纠删码、Vault、分片上传下载 | ✅ 已发布 `v0.2.0-alpha` |
| **M3** | 统一配置 + 规范编码 v1 + 迁移导入 | `config.toml`、Canonical Profile v1、ATor 数据包 `import`、`migrate`、md5 能力寻址下载与加密 Manifest 复制；中继不存书、daemon 任务 API | ✅ 已完成（`0.3.5`–`0.3.10-alpha`） |
| **M4** | 桌面 UI（GPUI Kit）与测试网账本 | Dashboard/本地书目/下载/上传与导入/Rebalance/Arca Credit/设置/诊断、常驻节点托管、托盘/单实例/自启、实时 peer 状态；待完成：多语言细化、志愿者引导 | 🚧 开发中（核心页面与账本已实现） |
| **M5** | 外部检索桥接（原内置 FTS5 索引已取消） | 使用 Swarmholler 等外部工具检索，取其确认的 `md5` 调用 `download md5:<hex>`；ArcaNet 专注哈希寻址的 P2P 存储与分发；本地 `list`/Library 仅管理本机书目 | 调整后方案 |

## 项目结构

```text
ArcaNet/
├── apps/
│   ├── arcanet-node/          # 统一二进制入口（run/upload/download/lookup/list/import/rebalance/migrate/ledger/probe/diagnostics/config）
│   ├── arcanet-gpui-spike/    # GPUI Kit 技术验证（非默认成员）
│   └── arcanet-desktop/       # GPUI 桌面端（M4，常驻节点托管 + Dashboard + Arca Credit）
├── crates/
│   ├── arcanet-api/           # 本地 Axum HTTP/SSE API（状态、任务提交、书目/查询、账本）
│   ├── arcanet-config/        # CLI / daemon / 桌面端共用的 config.toml schema
│   ├── arcanet-core/          # 确定性加密、自适应 RS 纠删码、Canonical Manifest、PaymentProvider
│   ├── arcanet-import/        # ATor / Anna's Archive 数据包与元数据导入器
│   ├── arcanet-ledger/        # Arca Credit (ARC) 整数账本、奖励、托管结算与 vesting
│   ├── arcanet-storage/       # 本地分片仓库（5 GiB 配额、O(1) .stats.json/.index、LRU、哈希分桶）
│   └── arcanet-p2p/           # libp2p 网络层（QUIC/TCP/Kademlia/Relay/DCUtR/分片与账本协议）
├── docs/
│   ├── management/                # 开发文档套系（需求/技术/UI/测试/进度/部署）
│   ├── 后续策划-统一配置与迁移检索.md   # M3/M4/M5 策划
│   ├── M1-四节点联调调试文档.md
│   ├── M2-四节点分片传输调试文档.md
│   └── 第一期第一轮测试指南.md
├── tests/                         # 测试用例矩阵与自动化脚本
├── scripts/                   # 打包脚本
├── 设计文档.md
├── CHANGELOG.md
└── Cargo.toml
```

## 文档

### 开发文档套系（可审查 / 可测试 / 可追溯）

依据《智能体项目审查与 Windows 内网部署操作手册 V1.0》建立，基于实际代码事实编写：

- [文档套系索引](docs/management/README.md)
- [需求规格说明书](docs/management/01-需求规格说明书.md)（20 条需求，10 标准字段，P0/P1/P2）
- [技术设计文档](docs/management/02-技术设计文档.md)（架构、选型、流程、API、安全、部署限制）
- [UI 设计文档](docs/management/03-UI设计文档.md)（7 个页面）
- [需求追踪矩阵与测试补充](docs/management/04-需求追踪矩阵与测试补充.md)（REQ→测试追踪）
- [进度跟踪文档](docs/management/05-进度跟踪文档.md)（功能/问题/风险/版本四表）
- [Windows 内网部署方案](docs/management/06-Windows内网部署方案.md)（依赖盘点、断网验证、离线包、验收）
- [隐私模式威胁模型与设计](docs/management/07-隐私模式威胁模型与设计.md)（三档 off/relay/tor、三跳中继、边界声明）
- [文件审计系统设计](docs/management/08-文件审计系统设计.md)（A 层违法内容 / B 层法域合规、三层检测管道）
- [架构升级方案（最终版）](docs/management/09-架构升级方案.md)（硬内核 + 七 Seam + 四 Profile、Distribution 多模式分发、Phase 0~3）
- [存储节点选型与多后端分发分析](docs/management/10-存储节点选型与多后端分发分析.md)（社区/志愿者/付费节点对比、数百 TB 可行性与风险结论）
- [开源项目复用与工程增强清单](docs/management/11-开源项目复用与工程增强清单.md)（按痛点分级的开源组件选型、风险证据与 Phase 映射）
- [存储节点层架构与治理方案](docs/management/12-存储节点层架构与治理方案.md)（L0~L3 节点角色、准入治理、k-of-n 按重要度分档与降级规则、租约修复与恢复演练；D-03 已定案）
- [测试用例矩阵与自动化脚本](tests/test_cases.md) / [自动化执行脚本](tests/run_tests.py)

### 其他文档

- [设计文档（SDD v0.1）](设计文档.md)
- [开发日志](docs/开发日志.md)
- [后续策划：统一配置、规范编码、迁移导入与检索](docs/后续策划-统一配置与迁移检索.md)
- [M1 四节点联调调试文档](docs/M1-四节点联调调试文档.md)
- [M2 四节点分片传输调试文档](docs/M2-四节点分片传输调试文档.md)
- [第一期第一轮测试指南](docs/第一期第一轮测试指南.md)
- [更新日志](CHANGELOG.md)

## 许可证

本项目采用双许可，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)
