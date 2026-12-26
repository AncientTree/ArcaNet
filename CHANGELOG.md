# Changelog

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 规范，版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [0.3.13-alpha] - 2026-12-26

### Added

- **固定大小日志轮转与 `zstd` 压缩归档**：`[log]` 新增 `max_file_size_mb`（默认 `300`）、`max_backups`（默认 `10`）与 `compress`（默认 `true`）；`arcanet-node` 内置 `RotatingLogSink` 在 `node.log` 达到上限时自动切分重开并在后台线程以 `zstd` 流式压缩为 `.zst` 归档且自动清理最早备份；桌面端改为透传 `ARCANET_LOG_FILE`，不再直接锁住 `node.log` 文件句柄

### Changed

- **节点日志降噪**：外部依赖（如 `libp2p_*`）默认过滤级别收紧至 `warn`；将 `[Ping]`、`[Retry]`、对外供片/存片 `[Chunk]`、本地命中分片、逐片上传/下载/Rebalance 及单片 DHT `provider` 查询降级为 `debug!`

### Fixed

- 修复 macOS 平台下 `arcanet-desktop` `dialogs.rs` 缺少 `Command` / `Stdio` 导入导致的构建失败

## [0.3.12-alpha] - 2026-12-26

### Fixed

- **单本/多文件导入与上传账本申报统一**：抽取 `prepare_upload_artifact` 与 `flush_ledger_import_claims` 统一管道，使桌面端/CLI 的逐文件「本地导入」（`local_only`）、「上传」与目录「批量导入」全部申报 `ClaimCatalogImport` 与 `RegisterNonCatalogBooks`；节点在连上中继后立即注册，失败或 `"register first"` 时自动将未完成申报放回队列重试
- **下载未成功全额退款与结算去阻塞**：修改 `settle_download_timeout`，未交付足够重建全书的字节数（`< book_size` 或 0 回执）时一律全额退回买方托管金额；下载失败退出时客户端立即发起 `TimeoutDownload` 触发秒退，不再干等 10 分钟；客户端本地签名缓存 `BuyerChunkAck` 并由 `SettleDownload` 一次性批量提交，消除下载途中逐片写盘导致的结算回执超时
- **桌面端状态栏防遮挡与历史筛选**：`render_status_bar` 左侧任务状态文本改用自适应截断，右侧状态徽章与「日志 ▲/▼」按钮固定不收缩，防止长文件名将其挤出视野；修正 `LedgerHistoryFilter::Online` 匹配账本事件类型 `"online_lottery"`

## [0.3.11-alpha] - 2026-12-26

### Added

- **下载托管与支付凭据闭环（B1/B3）**：下载任务启用账本时在远端拉取前先执行 `OpenDownload` 托管锁定、本地全命中保持免费快速路径，并在完成后展示结算摘要；`DownloadOpened` 携带 relay Ed25519 签发的 `DownloadTicket` 作为 `ChunkRequest.voucher`，存储节点启用 `VoucherPolicy::RequireRelayTicket` 验证与 4 KiB 子分片 Merkle 存储证明（`subchunk_merkle`）
- **报价预检与激励细节（B2）**：本地 API 新增 `GET /api/v1/ledger/quote` 与 `GET /api/v1/ledger/details`（对应 `QueryDetails` / `Details` 协议），桌面端下载页增加费用预检提示条，Arca Credit 页面补充存储证明/导入归属详情卡片与变动历史分类筛选
- **多中继主/镜像账本同步（B4）**：新增 `ledger.primary_relay`、`ledger.primary_relay_addrs` 配置与 `ARCANET_LEDGER_PRIMARY_RELAY` 运行时路由，新增签名 `SyncSnapshot` / `Snapshot` 状态同步协议与镜像只读拦截，优先将写入路由至主中继并由镜像中继每 30 秒同步已验签状态
- **对抗与守恒回归测试**：补充部分回执超时按交付比例分配并销毁余量、转账图谱女巫合谋无法解锁非目录导入奖励、多买家多提供者混合结算供给守恒，以及主/镜像快照签名校验测试

## [0.3.10-alpha] - 2026-12-26

### Added

- `arcanet-api` 补充本地 HTTP/SSE 单元测试（覆盖 `/api/v1/status`、`/api/v1/diagnostics`、`/api/v1/config`、`/api/v1/library`、`/api/v1/lookup`、`/api/v1/tasks/{download,upload,import,rebalance}` 参数校验与单任务并发冲突，以及 `/api/v1/events` SSE 推送）

### Changed

- 升级工作区版本号到 `0.3.10-alpha`
- 扩展 GitHub Actions CI（`.github/workflows/ci.yml`）：Linux 测试覆盖 `arcanet-import` 与 `arcanet-api`，新增 `windows-latest` 任务检查 `arcanet-node` 与 `arcanet-desktop` 编译
- 同步更新中英文 README（补齐 Arca Credit 测试网账本、`migrate`/`ledger` 命令、`import` 任务 API、桌面端 8 页面及托盘/开机自启说明）
- 模块化重构 `arcanet-p2p` 与 `arcanet-desktop`：`crates/arcanet-p2p/src/lib.rs` 拆分为 `types`/`download_output`/`ledger_sync`/`relay`/`peer_tasks`/`peer`；`apps/arcanet-desktop/src/main.rs` 拆分为 `ui`/`library`/`daemon`/`dialogs`/`ledger_view`/`app` 与 `pages/{dashboard,library,transfer,ledger,settings,diagnostics}`

### Fixed

- 存储挑战过期后自动续期（`9024b7f`），旧版 relay 自动回退旧库存上报协议（`6b0a7fe`）

## [0.3.9-alpha] - 2026-12-24

### Added

- 桌面端 Arca Credit 页面拆分为“账户概览 / 变动历史”双子视图；检查点合并为默认折叠的“账本校验详情”；变动历史改为自适应窗口高度的单滚动条布局，记录显示本地时间与中文事件名称
- 桌面端将 Faucet 领取状态记录到配置 `ledger.faucet_claimed`，已领取后隐藏领取按钮；relay 账户查询新增 `faucet_claimed` 字段，并继续在账本侧强制单次领取
- 存储奖励库存改为流式分批上报（32 字节原始 chunk ID），relay 按白名单过滤去重并缓存权重；仅在本地库存变化或重连/relay 重启后按需同步，不再每小时全量扫描
- 桌面端本地书目支持分页（25 本/页）并缓存书目列表；上传/分享页移除标题/作者输入框，本地导入按钮置于分发按钮之前且统一为普通按钮
- Vault 新增紧凑 `.stats.json` 与分桶 `.index`，旧 `.meta.json` 启动时自动流式迁移并删除

### Changed

- 节点与桌面端大幅降低内存占用和启动耗时：Vault 统计改为 O(1) 读取、本地书目与账本历史异步加载、Kademlia provider 公告按需限速、Manifest 登记流式分批
- 收益记录文案改为中性表述（“在线奖励”“测试网初始发放”等）
- 新增 `InventoryBatch` 账本库存协议，relay 与存储节点需同步升级

### Fixed

- 修复本地书目“原始文件名”列过宽挤压其他列、长文件名撑破页面宽度的问题
- 修复 Provider 公告队列和 Manifest 登记导致的内存飙升与定时任务抖动；Provider 公告遇到容量错误时暂停 60 秒
- 修复桌面端启动时同步加载本地书目与 Vault 元数据导致的界面卡死/无响应

## [0.3.8-alpha] - 2026-12-24

### Added

- 新增 Arca Credit（ARC）测试网账本系统：整数账本、在线抽奖、存储奖励、下载托管结算、导入双轨奖励与 150 期 vesting/抽查/销毁状态机
- relay 账本协议 `/arcanet/ledger/0.1.0`、持久化 `ledger/state.json`、签名检查点、测试网重置与 Faucet
- 下载托管流程：`BuyerChunkAck` Ed25519 验签、超时自动结算、按字节比例分配提供者奖励与随机奖励
- 转账系统：可配置税率、冷却时间、每日限额、账户年龄限制与关联账户判定
- 合法 Manifest 自动登记：Peer 自动上报本地 Manifest，relay 校验后自动计入存储奖励白名单
- 账户变动历史：记录 Faucet、抽奖、存储、下载、导入、转账等余额变化，并提供 `/api/v1/ledger/history` 与桌面端“查看变动历史”
- relay 模式启动本地 API，支持按 PeerId 查询账户余额与检查点
- 桌面端新增 Arca Credit 页面：余额、在线分钟、检查点签名校验、Faucet、转账与账户变动历史
- 新增 `ledger` CLI 子命令：`account`、`faucet`、`checkpoint`、`history`、`transfer`、`reset`、`build-catalog`、`export-manifests`
- 桌面端首次启动自动在缺少 `[ledger]` 段时追加 `enabled = true`，不覆盖已有配置；支持可配置在线抽奖间隔 `online_interval_min_secs/max_secs`

## [0.3.7-alpha] - 2026-12-23

### Fixed

- 修复 GUI 状态轮询期间 `/api/v1/status` 调用 `Vault::open` 并发清理 `.tmp` 分片临时文件、可能导致上传/导入写入分片报“系统找不到指定的文件”的问题
- 状态与诊断查询改为只读 Vault 统计，不再删除临时分片或重写 `.meta.json`，并缓存/刷新分片数量与占用

## [0.3.6-alpha] - 2026-12-23

### Added

- 新增 `arcanet-node migrate --to <目录>`：临时目录复制、逐文件内容校验、更新 `identity.data_dir` 后清理旧数据目录
- 桌面端新增“任务限制”设置：可开启单文件体积上限并按 MB 输入，默认关闭（不限制）；上传和导入均应用该限制
- 导入/上传结果在 GUI 日志中显示具体成功/失败/跳过数量与文件名；导入过程在底部状态栏与日志窗口显示文本进度条、`xx/xxx` 计数及当前文件
- `DaemonStatus` 新增 `task_progress` 字段，实时暴露导入阶段进度

### Changed

- 大批量导入优化：`encode_book_chunks` 逐分片编码降低大文件内存峰值；`Vault` 延迟写入 `.meta.json` 避免百万分片反复重写元数据；`import --md5-cache` 可复用 MD5 清单跳过重复全量扫描

## [0.3.5-alpha] - 2026-12-22

M3 开发中：统一配置 + Canonical 编码 v1 + 迁移导入基础（**不兼容 v0.2 旧数据/旧 CLI**）。

### Changed

- **桌面端系统托盘常驻**：新增 `system.auto_start` 与 `ui.close_to_tray` 配置；关闭窗口隐藏到托盘、单实例唤醒并置顶、托盘悬浮显示桌面端/节点内存占用、`--minimized` 静默启动与开机自启；节点心跳增加休眠唤醒后的引导节点/Relay 重连
- **发布包统一命名**：每个平台只提供一个压缩包 `arcanet-<version>-<target-triple>.zip/.tar.gz`（Windows 内含桌面端 + node，macOS 内含 `ArcaNet.app`，Linux 为 node CLI/daemon）；Release 为每个包提供对应 `.sha256`
- 默认监听端口由 `4001` 改为 `61216`（纪念 Anna's Archive 被查封的日期 6/12/16）；`network.port` 仍可在 `config.toml` 中自行修改。已有部署需同步更新 peer/relay 配置、`network.bootstraps` 里的端口以及防火墙 TCP/UDP 规则
- **macOS 适配**：`arcanet-config` 在 macOS 上默认使用 `~/Library/Application Support/ArcaNet/config.toml` 与 `~/Library/Application Support/ArcaNet/arcanet-data`（绝对路径，避免 Finder 启动时数据写到不可控的当前目录）；Windows/Linux 路径保持不变
- 桌面端文件夹选择器补齐 macOS 实现（`/usr/bin/osascript` 调用系统“选择文件夹”对话框），并在应用退出（Cmd+Q）时显式停止 GUI 托管的常驻节点
- 上传/分享页文件选择改为系统文件选择器（Windows `GetOpenFileNameW` / macOS `osascript`），支持一次选择多个文件并以列表展示、可单项移除或清空；daemon API `POST /api/v1/tasks/upload` 支持 `files` 数组，多文件按顺序逐个上传
- 新增独立库 `arcanet-import`（原 `arcanet-node` 内 import 模块）供 CLI 与 daemon 共用；daemon 新增 `POST /api/v1/tasks/import` 与 `PeerTask::Import`，桌面端“导入 ATor / Anna's Archive 数据包”接入并区分“仅导入到本地（不分发，单节点可用）”与“导入并分发到网络（Rebalance）”；导入完成后立即把本地分片与加密 Manifest 加入 provider 公告队列
- 明确 GUI 常驻节点即 peer 在线：`arcanet-node run` 对本机 Vault 分片与 `manifest_blobs` 响应 `Get`/`GetManifest`，导入到本地或上传后其他 peer 可在节点在线期间按 MD5 下载；中继仍不存储、不分发书籍数据
- 上传/分享页对任意选中的本机文件新增“仅导入到本机（不分发）”按钮（`UploadOptions.local_only` / API `local_only: true`）：全部分片与 Manifest 写入本机 Vault/书目并加入 provider 公告队列，单节点可用，不再要求 4 个在线存储节点；标题/作者输入对单文件本地导入同样生效
- 已选文件路径改为只读 `Input`（可鼠标选中/键盘复制任意子串）并增加“复制路径”按钮，方便从文件名中间复制标题；修复 Windows 文件/文件夹选择器在 GPUI UI 线程重入导致闪退的问题（改用独立 STA 线程）
- `download --output` 支持传入目录：自动按书目标题（脱敏）+ 推断后缀生成文件名；后缀优先取元数据原始 filepath 扩展名，其次按内容魔数识别（PDF/DjVu/EPUB/ZIP/CBZ、图片、文本等），无后缀路径补全后缀，默认 `.bin` 在可识别时自动改为正确扩展名
- 桌面端本地书目改用普通可滚动列表（修复虚拟列表在数据刷新后表头显示 `2/2` 但表格空白的问题），新增“格式”列（由来源 filepath 扩展名或标题扩展名推断 PDF/EPUB/TXT 等）；上传元数据记录原始文件路径来源以便推断格式
- 导入/上传时按二进制内容识别电子书格式并写入 `BookMetadata.format`：支持 PDF、DjVu、EPUB、MOBI/AZW/AZW3/PRC、CHM、LIT、FB2、TXT、HTML/XML、RTF、CBZ/CBR、ZIP/7z/RAR 及 Office/图片等；路径扩展名仅用于 ZIP/CFB/MOBI 等容器的细分提示；重新导入旧 manifest 时自动回填 format；下载自动命名优先使用 manifest 中记录的格式后缀
- **原始上传文件名优先**：`BookMetadata` 新增 `original_filename`（basename，含扩展名）；导入时从 upload_records/upload_files 的 `filepath` / `filepath_raw_base64` / `full_filepath_raw_base64` 提取，本地自定义上传取原文件名，单文件导入回退本地文件名；重新导入旧 manifest 自动回填。桌面本地书目第一列改为“原始文件名”，书名/作者降为次级列；过滤、CLI `list`/`lookup`、本地 API `/library` 均包含该字段。下载自动命名优先使用原始文件名（后缀仍以二进制识别结果校验/补全）
- 元数据读取按 zstd 魔数识别（支持 `.bt.xltd` 等未完成下载文件），遇到 `.xltd` 截断时保留已读部分并提示；`download --output` 为目录时默认取原始文件名，无原始文件名再用书目标题
- 新增 `scripts/package-macos.sh`：编译 `arcanet-node` + `arcanet-desktop`，组装 `ArcaNet.app`（Info.plist、同目录双二进制、可选 ad-hoc 签名）并输出 `.app.tar.gz`、节点 `.tar.gz` 与 `SHA256SUMS.txt`；`scripts/package.sh` 遇到 Darwin 会提示改用新脚本
- README 补充 macOS 构建、运行、Gatekeeper 去隔离、默认路径、防火墙与打包说明

### Added

- `arcanet-config`：CLI / daemon / WebUI 共用 `config.toml`
  - 默认路径 `%APPDATA%\ArcaNet\config.toml` / `~/.config/arcanet/config.toml`，支持 `--config`
  - `config init/path/show/get/set`，点路径（如 `network.bootstraps`）读写与校验
- `arcanet-core` Canonical Profile v1（`arcanet/chunking/v1`）
  - 确定性收敛加密：key/nonce 由 `book_id` 经 BLAKE3 derive_key 派生，同一文件跨平台/版本逐字节一致
  - 自适应分片：`shard_size = clamp(round_up(ceil((size+16)/2), 4 KiB), 4 KiB, 256 KiB)`，`K=2, M=2`
  - 小文件不再按 4 MiB 条带补零；分片上限 256 KiB，显著降低慢链路重试代价
  - `CoreManifest` + `ManifestEnvelope`（`manifest_id = BLAKE3(canonical core JSON)`），标题/作者/md5/sha256/来源记录写入可变 metadata
  - 黄金测试向量锁定跨平台一致性
- `arcanet-node` 子命令式 CLI：`run`、`upload`、`download`、`lookup`、`import`、`config`
  - 上传/下载为一次性任务，结束后自动退出；默认参数来自 config，可用 `--data-dir`、`--port`、`--bootstrap` 等临时覆盖
  - 上传自动把 manifest 保存到 `<data_dir>/manifests/<book_id>.json`，可另加 `--manifest-out`
  - `lookup` 支持 `md5:<32hex>`、`aacid:<...>`、`book:<64hex>` 精确查询本地 manifest 库
  - `list` 列出本地 manifest 库书目（title/author/size/md5/book_id，按标题排序；支持 `--missing-title`、`--filter`、`--json`）
  - `import` 导入 ATor/Anna's Archive `upload_files` 数据包：`--metadata` 可重复传入文件或目录，自动识别 `upload_files`（aacid→文件信息）/ `upload_records`（md5→filepath、exiftool/pikepdf 的 Title/Author/Creator、duxiu_ssid）/ `duxiu_records`（ssid→record.title/author 回退），支持 `.jsonl`/`.jsonl.seekable.zst`；md5/filesize 校验、按 `book_id` 去重并合并来源、已存在条目回填标题/作者、配额保护、`--dry-run`、`--max-file-size`
  - 无 AA 元数据时的本地嵌入式提取：GBK/GB18030/UTF-16 文本识别（不再把 GBK txt 标为 bin）、文本 `《书名》`/`书名：`/`作者：` 解析、PDF Info/XMP 标题作者解析；已存在 manifest 回填时不重新编码
  - 支持 `aacid__duxiu_files_` 元数据：按 md5 / original_md5 / original_pdf_md5 匹配目标文件并在 manifest 中追加 `annas_archive/duxiu_files` 来源
  - `arcanet-config` 新增 `volunteer.display_name` / `volunteer.consent_attribution` 志愿者署名配置；`arcanet-node diagnostics` 输出不含私钥的诊断 JSON（版本/PeerId/Vault 用量/书目数/署名配置）
  - 新增 `arcanet-api` 本地 HTTP/SSE API（默认 `127.0.0.1:17420`）：`/api/v1/status`、`/api/v1/library`、`/api/v1/lookup`、`/api/v1/config`、`/api/v1/diagnostics`、`/api/v1/events`；`run` 自动启动，`api` 子命令可单独启动
  - `rebalance` 子命令：扫描本地 manifests/vault，按 4 节点确定性放置推送分片并删除多余的本地副本（本地只保留约 1/4，dry-run 可预览）；`import --share` 导入后自动执行
  - 分片放置 `placement`：`BLAKE3(book_id || stripe_index || peer_id)` 排名选 4 个不同节点，每节点每条纹带最多 1 片；在线节点不足 4 个时拒绝分散
  - Kademlia Provider：分片写入/启动时 `start_providing`，删除时 `stop_providing`；下载在所有已连接节点都未命中时通过 `get_providers` 查找并拨号持有者
  - `upload` 改用确定性放置并要求 ≥4 个存储节点（本机 + 3 个在线节点），只把本机份额写入 Vault
  - **MD5 能力寻址（可取消内置全局检索）**：
    - `arcanet-core`：MD5 归一化与离线派生 `lookup_key`/`manifest_key`；`AMF1` 加密 Manifest blob（每次随机 nonce；AEAD 认证）
    - `/arcanet/chunk/0.1.0` 新增 `GetManifest` / `PutManifest` 及对应响应，Manifest blob 存独立 `manifest_blobs/<lookup_key>`（上限 8 MiB，不占用 Vault 哈希校验与 DHT Record 体积）
    - `download md5:<32hex> --output <FILE>`：本地 Manifest 命中则直接下载；否则向已连接节点与 Kademlia provider 查询并取回加密 Manifest，解密校验 `metadata.md5` 后复用现有分片下载；最终校验 `md5(plaintext)`；恶意/损坏 Manifest 自动拉黑该节点换源；无节点/离线给出明确提示
    - 上传完成后生成加密 Manifest 并复制到全部存储节点；`rebalance` 在分散分片时同步复制 Manifest；节点启动连接后自动为本地已有 Manifest 生成缺失 blob 并公告 provider
    - `duxiu_records` 元数据仅作可选本地导入信息，不参与 MD5 寻址；MD5 以导入文件实际字节为准（区分 ZIP 容器 md5 与单文件 md5）
  - `BookMetadata` 增加可选 `duxiu_ssid` 字段（读秀 SS 号）：导入时从 `upload_records` filepath 提取并写入，已有 manifest 回填；`list --json` / TSV 第 6 列、桌面 Library 过滤、`lookup duxiu:<ssid>` 与本地 API `/lookup`/`/library` 均支持；旧 manifest 无该字段仍可正常解析
  - **GPUI 桌面端完善**：左侧导航 6 个页面——本地书目（真实书目 673 本、实时过滤、书名/作者/读秀 SS/大小/MD5）、获取/下载（md5 或 manifest 路径，输出默认 `<data_dir>/downloads/`）、上传/分享（上传文件 + 导入 ATor/AA 数据包，可选 metadata 与 `--share`）、网络维护（Rebalance 预览/执行）、设置（读写共享 config.toml：数据目录/模式/端口/引导地址/上传目标/署名/语言/日志级别）、诊断/日志（运行 diagnostics 并展示命令输出）；耗时任务后台调用同目录 `arcanet-node` 一次性 CLI，并在界面显示忙碌状态与日志；标题/作者/SS/MD5 列截断防换行；MD5 列提供“复制”按钮（点击写入剪贴板并在日志提示）；侧栏不再常驻显示数据目录/配置路径，设置/诊断中的路径与任务日志中的 `C:\Users\<用户名>` 统一脱敏为 `HOME`；Windows release 隐藏控制台窗口；`scripts/package-windows.ps1` 同时产出桌面端 zip（内含 node + desktop）
  - 一次性 upload/rebalance 在连接不到足够节点时不再无限等待：未配置 `network.bootstraps` 且只有本机时立即报错；配置了引导节点/上传目标但未连上时 30 秒超时失败，避免 GUI 任务卡在“执行中”
  - 修复下载输入裸 MD5 被当作 manifest 路径的问题：GUI 与 CLI `download` 都接受 32 位裸 MD5 / `md5:<hex>` / manifest 路径；桌面日志去除 ANSI 转义码并支持滚动；本地无 manifest 且无 bootstraps 时立即给出清晰错误（不再等 60 秒）
  - **Dashboard 概览页**：桌面端新增首页 Dashboard——本地书目数/原始总大小、Vault 分片数/用量与配额占比、元数据完整度（有书名/读秀 SS/MD5）、加密 Manifest 数量、节点模式/端口/PeerId（支持复制）、引导/中继节点在线状态与 RTT、快捷入口；启动与点击“刷新状态”时自动探测中继（`arcanet-node probe` 共用节点 `identity.key`/同一 PeerId，5 秒退出；端口被运行中节点占用时跳过探测）
  - **中继节点不再存储书籍数据**：relay 启动时不创建/不打开 Vault 与 manifest_blobs，只保留 `identity.key` 和上限 4096 条的 `seen_peers.json`（记录见过的 PeerId/agent/listen_addrs）；relay 拒绝 Put/PutManifest；peer 通过 Identify agent version（`arcanet-relay/`）识别中继，并在上传/下载/Rebalance 中排除中继节点
  - 存储配额 `network.quota_bytes` 最小 1 GiB；桌面设置新增 quota GiB 编辑项
  - 桌面端调用 CLI 子进程时 Windows 使用 `CREATE_NO_WINDOW`，刷新状态不再弹出 cmd 窗口，按钮显示“刷新中…”
  - 设置页署名同意改为标准 Switch 开关，并在旁边明确显示“当前：已开启 / 已关闭”
  - **只开 GUI 即常驻在线**：桌面端启动时自动启动并托管 `arcanet-node run`（或附着已运行的 CLI 节点），关闭 GUI/停止按钮停止托管节点；同一 `identity.key`；两个只打开 GUI 的 peer 连接相同 bootstrap 后能互相发现
  - `arcanet-node run` 启动本地 API 与任务通道；新增 `GET /api/v1/status` 实时 `daemon` 状态（connected_peers/roles/RTT/online_peers/current_task/last_result）、`POST /api/v1/tasks/download|upload|rebalance`；`/api/v1/events` SSE 改为 1 秒推送实时状态；桌面端下载/上传/Rebalance/诊断改为调用该 API，不再为每次操作启动一次性节点
  - Dashboard 显示“存储节点（含本机）：N/4（中继不存储书籍数据）”；GUI 导入数据包暂标记“待接入”，仍使用 CLI
  - 修复跨公网两 PC 无法自动发现：Identify 不再向公网对端添加 loopback/私网监听地址（避免用 127.0.0.1 拨号打到自己、避免 Kademlia 收录不可达地址）；Provider 公告改为限速队列（最多 8 个并发、每 250ms 推进），修复启动时数千个 `start_providing` 刷爆中继 Kademlia 子流上限导致断连的问题；`dial_peer` 仅作可选加速，不再是发现前提
  - 桌面端设置页：`network.bootstraps` 与 `tasks.upload_targets` 改为标签输入（输入出现“待添加”候选，Enter 或点击“添加”录入、粘贴多个自动拆分、chips 支持 × 删除、实时 Multiaddr/PeerId 校验与去重）；保存时自动序列化为 TOML 数组，无需手输逗号/引号；设置页增加滚动并全宽显示两个标签编辑器
  - 新增 CLI `arcanet-node probe [--wait N]`：输出 bootstraps 与已连接节点的 JSON（含 connected、rtt_ms、is_bootstrap）；probe 使用与节点相同的 `identity.key`（同一 PeerId），若配置端口已被运行中的节点占用则返回 `{"skipped":"port_in_use"}` 并跳过探测，避免同一 PeerId 重复连接；Dashboard 显示与操作始终基于 `<data_dir>/identity.key`
- `crates/arcanet-node/src/import.rs`：AAC 数据包解包/导入协议与魔数类型提示
- 文档：新增 `docs/开发日志.md`（数据包格式、解包方式、实测结果）

### Changed

- 上传/下载使用 v2 `ManifestEnvelope`（`core` + `manifest_id` + `metadata`），下载时校验 `manifest_id`
- `encode_book` 改为确定性编码并返回 md5/sha256；移除随机 key/nonce 与旧 `Manifest` 结构
- 文档：新增 `docs/后续策划-统一配置与迁移检索.md`；README 改为 config 驱动 CLI
- 路线图调整：取消内置全局 FTS5/AAC 检索索引（原 M5），改用 Swarmholler 等外部检索工具；ArcaNet 仅接收其确认的 `md5` 并通过能力寻址下载

### Remaining for M3

- 大文件流式编码（当前整文件内存编码，`import` 默认跳过 >32 MiB 文件）
- 下载缓存/断点续传与更完善的传输可靠性
- `import` 结果向网络推送/播种（`import --upload`）与 PackIndex 索引表
- 本地 API `POST /api/v1/fetch` 与 daemon 任务通道整合（需 GUI/API 进程内任务队列）

### Tests

- `arcanet-core` 29 项、`arcanet-p2p` 9 项单元测试通过（含 MD5 派生、Manifest blob 加解密/篡改/错 md5、chunk 协议 Manifest 消息、ManifestStore）
- 本地 4 节点端到端：上传 120 KiB 文件 → 4 分片分布于 A/B/两个 relay → 停止 B → 新节点 C 仅凭 `md5:<hex>` 经网络取回并解密 Manifest、从 relay 拉取 2 片还原 → 文件字节与 MD5 完全一致；A/B/r1/r2/C 均持有本地加密 Manifest blob

## [0.2.0-alpha] - 2026-12-19

对应设计文档里程碑 **M2：分片存储与 P2P 传输**。

### Added

- `arcanet-core`：核心原语
  - AES-256-GCM 整文件加密（随机 32B key + 12B nonce）
  - RS(2,2) 纠删码 `encode_book` / `decode_book`（4 MiB 条带 → 4 个 2 MiB 分片，密文填充后再分片）
  - Manifest JSON（`version`/`book_id`/`crypto`/`erasure`/`stripes`）及严格校验
  - `ChunkRequest { chunk_id, voucher }` 与 `ZeroCostPaymentProvider`
- `arcanet-storage`：本地分片仓库 `Vault`
  - 目录 `<data-dir>/vault/<id[0..2]>/<chunk_id>`，仅存内容寻址密文分片
  - 默认 5 GiB 配额、LRU 淘汰、哈希校验、原子写入、元数据持久化
- `arcanet-p2p`：分片传输协议 `/arcanet/chunk/0.1.0`
  - 自定义 CBOR Codec（16 MiB 帧上限，解决内置 1 MiB 请求上限）
  - 分片 `Put` / `Get` 服务接入 relay 与 peer 节点
  - relay circuit 限额提升至 1 GiB / 10 分钟（原默认 128 KiB / 2 分钟）
  - 上传轮询分发到 本机 + `--target` 节点；下载本地优先、远端拉取、按条带 K 片重组（容忍任意 2 节点离线）
  - 下载按条带按需请求分片，候选分片轮换，单个分片失败不再拖死整个任务；按 Ping RTT 优先选择低延迟节点
  - 启用 libp2p DNS 特性：`--bootstrap` 支持 `/dns4/<域名>` 等域名 multiaddr，`--public-ip` 支持 IPv4/IPv6/域名
  - 中继预约改为连接建立后立即触发，避免启动时的预约竞态
- `arcanet-node`：新增 `--quota-bytes`、`--upload`、`--title`、`--author`、`--manifest-out`、`--target`、`--download`、`--output`、`--exit-after-task`
- 文档：`docs/M2-四节点分片传输调试文档.md`；`设计文档.md` 补充 M2 设计章节

### Tests

- `arcanet-core` 21 项、`arcanet-storage` 7 项、`arcanet-p2p` 3 项单元测试
- 本机四实例端到端验证：10 MiB 文件 → 12 分片分布于 4 节点，还原 SHA-256 一致；停 2 节点后仍可还原
- 跨机器四节点验证：7.5 MB PDF → 2 条带 8 分片分布到 2 台 VPS + PC-A + PC-B，PC-B 还原并校验通过；关闭节点后按剩余可用分片重组成功

### Known Issues

- 整文件一次性加解密，内存峰值约为文件大小的数倍
- M2 的 manifest 需手工复制到下载方（索引/API 在 M3/M4 实现）
- 真实跨 NAT 打洞复测仍为 M1 遗留项
- 跨境慢速/丢包链路下 2 MiB 分片传输可能极慢（接近请求超时上限）

## [0.1.0-alpha] - 2026-12-19

首个公开测试版本，对应设计文档里程碑 **M1：多点在线与内网穿透**。

### Added

- `arcanet-p2p`：基于 libp2p 0.54 的 P2P 网络层
  - 持久化 Ed25519 节点身份（`identity.key`），重启后 `PeerId` 保持不变
  - 传输层支持 QUIC v1（UDP 4001）与 TCP + Noise + Yamux（TCP 4001）
  - Kademlia DHT（`/arcanet/kad/0.1.0`）、Identify（`/arcanet/id/0.1.0`）、Ping、AutoNAT
  - Circuit Relay v2 中继预约与中继连接
  - DCUtR 内网穿透打洞，自动将中继连接升级为 UDP 直连
  - 15 秒周期自动重试：中继断线重拨、预约丢失后重新申请、目标节点断开后经中继重连
- `arcanet-node`：统一二进制，支持 `--mode relay`（公网 VPS）与 `--mode peer`（家用 PC）
  - 命令行参数：`--mode`、`--port`、`--data-dir`、`--public-ip`、`--bootstrap`、`--dial-peer`
  - 支持 `--version` 查看版本
- 联调文档：`docs/M1-四节点联调调试文档.md`（四节点拓扑、预期日志、常见问题排查）
- 项目文档：`设计文档.md`（总体架构、协议规范与 M1–M4 里程碑）

### Known Issues

- 真实跨 NAT 打洞（DIRECT 地址为公网 NAT 映射地址）尚待按联调文档 5.1 节隔离虚拟网后复测
- M2 及以后的加密、纠删码、本地仓库、检索与 WebUI 尚未实现

[0.2.0-alpha]: https://github.com/AncientTree/ArcaNet/releases/tag/v0.2.0-alpha
[0.1.0-alpha]: https://github.com/AncientTree/ArcaNet/releases/tag/v0.1.0-alpha
