# ArcaNet

**English** | [简体中文](README.zh-CN.md)

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-1.93%2B-orange.svg)](https://www.rust-lang.org)
[![Release](https://img.shields.io/github/v/release/AncientTree/ArcaNet?include_prereleases&label=release)](https://github.com/AncientTree/ArcaNet/releases)


> **Do not destroy knowledge.** 
> 
> Books, papers, and articles are written with the support of taxpayers worldwide, the authors' families, and the authors' own efforts. Knowledge belongs to everyone and must not be destroyed for the special interests of a few.*

## About ArcaNet

ArcaNet is a decentralized distributed storage network built with Rust and libp2p. It consists of a node daemon (`arcanet-node`) and a GPUI desktop client (`arcanet-desktop`), supporting public-VPS relay nodes and home-broadband peer nodes, with Circuit Relay v2 + DCUtR for cross-NAT connectivity.

> **Current status**: `v0.2.0-alpha` was the legacy M1/M2 release; `master` (`0.3.10-alpha`) has implemented M3 (unified `config.toml`, Canonical Profile v1, ATor/AA pack `import`, `migrate`, **MD5 capability-addressed download**, Relay/Storage separation, and daemon task API), M4 desktop (GPUI Kit: Dashboard, Local Library, Download, Upload/Share with pack import, Network Maintenance, Arca Credit, Settings, Diagnostics, system tray/single-instance/auto-start), and the **Arca Credit (ARC)** testnet ledger. The original M5 built-in global search has been **cancelled** and replaced by external search tool bridging (e.g., Swarmholler). See [Roadmap](#roadmap) and [`docs/后续策划-统一配置与迁移检索.md`](docs/后续策划-统一配置与迁移检索.md).

## Features

Implemented:

- **Persistent identity**: Ed25519 key stored in `<data-dir>/identity.key`; `PeerId` stays the same across restarts
- **Dual transports**: QUIC v1 (UDP 61216) preferred, TCP + Noise + Yamux (TCP 61216) fallback
- **Node discovery**: Kademlia DHT (`/arcanet/kad/0.1.0`) + Identify + Ping + AutoNAT
- **NAT traversal**: Circuit Relay v2 reservations/connections, DCUtR hole punching upgrades connections to direct UDP
- **Automatic recovery**: retries relay dialing, reservations, and target peer dialing every 15 seconds
- **DNS support**: `--bootstrap` accepts `/dns4/<domain>/...` multiaddrs; `--public-ip` accepts IPv4/IPv6/domain names
- **Local shard vault**: default 5 GiB quota (minimum 1 GiB), content-addressed `vault/<id[0..2]>/<chunk_id>`, compact `.stats.json` & `.index` for O(1) stats, LRU eviction and hash verification
- **Sharded P2P transfer**: `/arcanet/chunk/0.1.0` (CBOR, 16 MiB frame limit); stripe reconstruction with K shards tolerates any 2 nodes offline
- **Relay/storage role separation**: relays only handle P2P discovery, relaying, recorded seen PeerIds (`seen_peers.json`, capped at 4096 entries), and optional testnet ledger coordination. They never create or write to Vault or manifest_blobs and reject `Put`/`PutManifest`. Peers identify relays via the Identify agent version and exclude relays from upload/download/Rebalance
- **Automatic peer discovery across WAN**: Identify only accepts public listen addresses on public connections (filters `127.0.0.1`/private addresses); provider announcements are throttled through a queue (max 8 concurrent) to avoid startup `start_providing` bursts exhausting relay Kademlia inbound substream limits. Two peers configured with the same bootstraps discover each other automatically; `dial_peer` is only an optional accelerator
- **Canonical Profile v1 (M3)**: deterministic encryption (key/nonce derived from `book_id`), adaptive `4 KiB–256 KiB` shards, `ManifestEnvelope` (`manifest_id = BLAKE3(canonical core)`)
- **Unified configuration (M3)**: CLI, daemon, and desktop share `config.toml`; `run/upload/download/lookup/list/import/rebalance/migrate/ledger/config` subcommands avoid repeating many arguments
- **MD5 capability addressing (M3)**: upload/import generates and replicates an encrypted Manifest (`AMF1` blob with a key derived offline from MD5); storage nodes only see lookup_key and ciphertext. `download <32-hex md5 | md5:<32hex>>` resolves the encrypted Manifest through peers/DHT providers, decrypts it, downloads chunks, and verifies the final file MD5
- **Metadata extension**: optional `BookMetadata.duxiu_ssid` (DuXiu SS number, backfilled during import), `format`, and `original_filename`, supported by `lookup duxiu:<ssid>`, `list --json`, and desktop library filtering
- **Arca Credit (ARC) testnet ledger**: `/arcanet/ledger/0.1.0` relay-coordinated integer ledger supporting Faucet, online lottery, streaming `InventoryBatch` storage rewards with auto-renewing challenges, Ed25519-signed download escrow settlement (`BuyerChunkAck`), import dual-track rewards with 150-period vesting, automatic legal Manifest registration, transfers, signed checkpoints, and account balance history
- **Persistent daemon and local API**: `arcanet-node run` starts the local Axum API (default `127.0.0.1:17420`) and task channel (relay mode also exposes local API for ledger queries); `GET /api/v1/status` returns live `daemon` status, `POST /api/v1/tasks/{download,upload,import,rebalance}` submits tasks to the running node, and `/api/v1/events` pushes status every second
- **GPUI desktop client (M4)**: opening the GUI automatically starts and manages a persistent `arcanet-node run` (or attaches to an existing CLI node) and stops the managed node when the GUI closes or the Stop button is clicked. Supports system tray residency, single-instance wake, and auto-start; includes Dashboard, paginated Local Library, Download, Upload/Share (with ATor/AA pack import), Network Maintenance, Arca Credit, Settings, and Diagnostics/Logs

## Download and Installation

Download the archive for your platform from [GitHub Releases](https://github.com/AncientTree/ArcaNet/releases). Artifact naming:

```text
arcanet-<version>-<target>.zip      # Windows (desktop + node, one package)
arcanet-<version>-<target>.tar.gz   # Linux (node CLI/daemon, one package)
arcanet-<version>-<target>.tar.gz   # macOS (ArcaNet.app with desktop + node, one package)
```

`<target>` is the Rust target triple, for example `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, or `aarch64-apple-darwin`. Each platform has one archive for users to download; it contains the executables, `README.md`, `CHANGELOG.md`, `LICENSE-MIT`, and `LICENSE-APACHE`. Release pages also provide a matching `.sha256` checksum file for each archive.

> Note: the released `v0.2.0-alpha` uses the old flag-based CLI and randomized encryption format. Starting with M3 on `master`, the project uses unified config subcommands and deterministic Canonical encoding, and is not compatible with v0.2 data.

## Quick Start (config-driven)

In the examples below, `<...>` denotes placeholders to replace (public IP, `PeerId`, etc.). Default configuration paths:
Windows `%APPDATA%\ArcaNet\config.toml`; macOS `~/Library/Application Support/ArcaNet/config.toml`; Linux `~/.config/arcanet/config.toml`. Use `--config <PATH>` to specify another path. The default data directory is `./arcanet-data` under the current directory on Windows/Linux and `~/Library/Application Support/ArcaNet/arcanet-data` on macOS.

Precedence: CLI temporary flags > environment variables > `config.toml` > built-in defaults.

### 1. Initialize configuration

```powershell
.\arcanet-node.exe config init
.\arcanet-node.exe config set identity.data_dir "D:/arcanet-data"
.\arcanet-node.exe config show          # show current configuration
```

### 2. Start a relay/bootstrap node (public VPS, foreground)

```bash
./arcanet-node config init
./arcanet-node config set identity.data_dir "/var/lib/arcanet-r1"
./arcanet-node config set network.mode relay
./arcanet-node config set network.public_ip <PUBLIC_IP>
./arcanet-node run
```

The relay startup log prints `Local PeerId` and bootstrap addresses and explicitly notes that it is in relay/discovery-only mode and does not store book chunks or Manifests. Relay disk usage is limited to `identity.key` and `seen_peers.json`; legacy `vault/` and `manifest_blobs/` directories can be deleted manually. Make sure **UDP 61216** and **TCP 61216** are allowed through the firewall.

### 3. Start a peer node (PC-A / PC-B, foreground)

```powershell
# PowerShell 5 strips double quotes passed to the exe; double quotes in array values must be escaped with backticks `
.\arcanet-node.exe config set network.bootstraps "[\`"/ip4/<RELAY1_IP>/udp/61216/quic-v1/p2p/<RELAY1_PEER_ID>\`", \`"/ip4/<RELAY2_IP>/udp/61216/quic-v1/p2p/<RELAY2_PEER_ID>\`"]"
# Optional: manually specify a target for faster direct connection; not required for automatic relay + Kademlia discovery
.\arcanet-node.exe config set network.dial_peer <TARGET_PEER_ID>
.\arcanet-node.exe run
```

Confirm the log shows `Listening on .../p2p-circuit/...` and `[Connected]` to relays/other peers (`Type=DIRECT` may appear after DCUtR). Two peers only need the same bootstraps and to be online at the same time to discover each other; `dial_peer` is not required.

### 4. Upload / lookup / download (M3 CLI)

```powershell
# Configure upload target nodes (storage nodes = this node + these targets; ordinary peers only, not relay VPS)
.\arcanet-node.exe config set tasks.upload_targets "[\`"<PC_B_PEER_ID>\`", \`"<PC_C_PEER_ID>\`", \`"<PC_D_PEER_ID>\`"]"

# Upload (one-shot task, exits when done; manifest is saved to <data_dir>/manifests/<book_id>.json; --manifest-out also supported)
.\arcanet-node.exe upload D:\test\sample.bin --title "Sample" --author "ArcaNet"

# Exact lookup in the local manifest library by md5 / aacid / book_id
.\arcanet-node.exe lookup md5:<32-hex md5>

# Download using only the MD5: resolve the encrypted Manifest from the network automatically
# Bare 32-hex MD5 without the prefix is also accepted
.\arcanet-node.exe download <32-hex md5 | md5:<32hex>> --output D:\test\restored.bin

# You can still download directly from a manifest file
.\arcanet-node.exe download D:\arcanet-data\manifests\<book_id>.json --output D:\test\restored.bin
```

### Using External Search Tools Such as Swarmholler

ArcaNet no longer includes built-in global title/author search. After searching an external catalog such as [Swarmholler](https://github.com/emberian/swarmholler), use only the `md5` field (32 hex characters) from the result JSON:

```powershell
# Search in Swarmholler and obtain a result containing md5 (results without md5 cannot use this path)
.\swarmholler --json --title "..."   # take "md5" from the result

# Pass it to ArcaNet; succeeds only when that exact file has been imported into ArcaNet and its peers are online
.\arcanet-node.exe download md5:<md5 from result> --output D:\test\book.pdf
```

Notes:

- MD5 identifies **exact file bytes**, not a cross-library book ID; the same book in different scans/formats/packaging has different MD5 values. No universal book ID covers both foreign libraries and DuXiu.
- Swarmholler's `md5_reported`, `md5_candidates`/`sha*_candidates`, `source_id`, `btih`, etc. are not ArcaNet Manifest keys; bridging uses only the confirmed `md5`.
- Nodes automatically publish and replicate encrypted Manifests after upload/import. Existing local libraries generate and announce local Manifests after restart; running `rebalance` also copies Manifests to other storage nodes.

> Full four-node integration steps are in [`docs/M2-四节点分片传输调试文档.md`](docs/M2-四节点分片传输调试文档.md) (CLI examples there use the legacy v0.2.0-alpha flag style; after moving to config, put the corresponding values in `config.toml` and call `run/upload/download`).

## Desktop Client (GPUI Kit)

Build and run:

```powershell
cargo build --release -p arcanet-desktop
.\target\release\arcanet-desktop.exe
```

macOS builds from the same code (Xcode Command Line Tools + Rust); `scripts/package-macos.sh` packages `ArcaNet.app`. The folder picker button is native on Windows and macOS; Linux does not have a folder picker yet (enter the path manually).

The desktop client shares the same `config.toml`, data directory, and `identity.key` as `arcanet-node`. When the GUI opens:

- If no node is running locally, the GUI starts and manages `arcanet-node run` (persistent, same PeerId); closing the GUI or clicking Stop stops it.
- If a CLI node is already running, the GUI attaches without starting a second node.
- Two GUI-only users connected to the same bootstraps stay online and discover each other through relays/Kademlia; Dashboard displays node status, connected relays/ordinary peers, RTT, and online ordinary peer count.
- Download, upload, pack import, and Rebalance run through the local API task channel of the running node (`127.0.0.1:17420/api/v1/tasks/*`), avoiding a second node with the same identity.
- Relays do not store book data. Distributed upload (`upload` without local-only) and Rebalance require this node + 3 online ordinary peers (4 storage nodes total); Dashboard shows "storage nodes (including this node): N / 4". Local-only file import and local pack import work with a single online node.

Current pages:

- **Dashboard**: local library/Vault usage/metadata completeness/encrypted Manifest stats; node status (GUI-managed / attached CLI), PeerId (copyable), live connected relays/ordinary peers and RTT, storage node N/4 hint; start/stop node and refresh status
- **Local Library**: paginated (25 items/page) with **original upload filename** as the first (primary) column, followed by format, size, title, author, MD5; title/author are secondary information, preferring `metadata.original_filename` (falling back to source path basename/title). Supports live filtering by filename/title/author/format/MD5/duxiu_ssid/book_id
- **Download**: enter `md5:<32hex>` or a manifest path; output path can be left empty (defaults to `<data_dir>/downloads/`)
- **Upload / Share**: choose files through the system file picker (multi-select supported, processed one by one; selected paths are selectable/copyable read-only inputs with a "Copy path" button). Two actions are available for any file: "Import locally only (no distribution)" stores all chunks and the Manifest in the local Vault/library and announces local providers with just one online node; "Upload and distribute (requires 4 storage nodes)" distributes Canonical shards across this node and online ordinary peers and publishes the encrypted Manifest. Also supports **importing ATor/Anna's Archive data packs** (optional metadata paths to restore title/author/duxiu_ssid; local-only import or import + Rebalance distribution)
- **Network Maintenance**: Rebalance preview / execute (also replicates encrypted Manifests; relays do not store data)
- **Arca Credit**: dual sub-views ("Account Overview / Balance History") showing ARC balance, online minutes, collapsible ledger checkpoint verification details, single-claim testnet Faucet, and ARC transfers
- **Settings**: edit and save `config.toml` fields for data directory, storage quota (≥1 GiB), per-file task limit (`tasks.max_file_size_mb`), network mode/port, volunteer attribution (switch + current state text), UI language, close-to-tray, auto-start, ledger enablement, and log level. **Bootstrap addresses (Multiaddr) and upload targets (PeerId) use tag inputs**: typing shows an "Add" suggestion; press Enter or click Add to turn it into a chip (pasted comma/newline-separated entries are also supported), and click × to remove. Saving writes proper TOML arrays automatically without manual commas/quotes. Restart the node after changing data directory/port/bootstraps
- **Diagnostics / Logs**: display configuration and data directory; retrieve diagnostics JSON from the daemon API into the log area

### Local API and Tasks

`arcanet-node run` starts the local API (default `127.0.0.1:17420`; peer mode exposes full status/library/tasks, and relay mode exposes status/diagnostics/ledger queries):

- `GET /api/v1/status`: config/library/Vault stats plus live `daemon` fields (`running`, `peer_id`, `connected_peers` with `is_relay`/`rtt_ms`, `online_peers`, `online_relays`, `current_task`, `last_result`, `task_progress`)
- `GET /api/v1/events`: SSE pushing the same status every second
- `POST /api/v1/tasks/download`: `{ "alias": "md5:<hex> | <manifest path>", "output"?: "..." }`
- `POST /api/v1/tasks/upload`: `{ "files": ["..."], "title"?: "...", "author"?: "...", "local_only"?: bool }` (single-file `"file": "..."` remains supported; multiple files are uploaded sequentially)
- `POST /api/v1/tasks/import`: `{ "path": "pack directory or file", "metadata"?: ["..."], "max_file_size"?: bytes, "limit"?: N, "dry_run"?: bool, "share"?: bool }` (`share=false` imports locally on a single node; `true` runs Rebalance distribution after import)
- `POST /api/v1/tasks/rebalance`: `{ "dry_run"?: bool }`
- `GET /api/v1/library`, `GET /api/v1/lookup`, `GET /api/v1/diagnostics`, `GET/PUT /api/v1/config`
- `GET /api/v1/ledger/account`, `POST /api/v1/ledger/faucet`, `GET /api/v1/ledger/checkpoint`, `GET /api/v1/ledger/history`, `POST /api/v1/ledger/transfer`, `POST /api/v1/ledger/reset`

Only one daemon task runs at a time; submitting another returns `409`. The desktop client and running node share the same `identity.key`.

## CLI and Configuration

| Command | Description |
| --- | --- |
| `arcanet-node config init [--force]` | Generate the default config file |
| `arcanet-node config path` / `show` | Print config path / current config |
| `arcanet-node config get <key>` / `set <key> <value>` | Read/write config keys |
| `arcanet-node run` | Start the daemon (`network.mode`: `peer` / `relay`); peer mode also starts local API/task channel; relay mode stores no books |
| `arcanet-node upload <FILE> [--title T] [--author A] [--manifest-out P] [--target PEER]...` | Encode and distribute a file, then exit |
| `arcanet-node download <MANIFEST\|32-hex MD5\|md5:HEX> --output <FILE>` | Fetch chunks from a manifest file or file MD5 (resolving encrypted Manifest over the network), restore and exit |
| `arcanet-node lookup <md5:...\|aacid:...\|duxiu:...\|book:...>` | Exact lookup in the local manifest library (`duxiu:<ssid>` queries optional DuXiu SS numbers) |
| `arcanet-node list [--missing-title] [--filter TEXT] [--json]` | List title/author/size/md5/book_id/duxiu_ssid from the local manifest library (sorted by title; `--json` outputs JSON Lines) |
| `arcanet-node import <PACK_DIR\|FILE> [--metadata <FILE_OR_DIR>]... [--max-file-size N] [--dry-run] [--share] [--md5-cache FILE]` | Import an ATor/AA `upload_files` pack into local canonical storage; `--metadata` auto-detects `upload_files`/`upload_records`/`duxiu_records` (restores title/author/original path and verifies md5); `--share` connects to the network and distributes shards across nodes after import |
| `arcanet-node migrate --to <DIR> [--from DIR] [--keep-source] [--dry-run]` | Migrate data directory with temp-copy and byte-for-byte verification, update `identity.data_dir`, and clean up the old directory |
| `arcanet-node ledger <account\|faucet\|checkpoint\|history\|transfer\|reset\|build-catalog\|export-manifests>` | Query/claim/transfer Arca Credit testnet balances, verify checkpoints, or build catalog/manifest whitelists |
| `arcanet-node probe [--wait 5]` | Connect to bootstrap/relay nodes with the same `identity.key`, print online status and RTT JSON, then exit; if the configured port is occupied by a running node, prints `{"skipped":"port_in_use"}` and skips probing (diagnostic tool for CLI use; Dashboard no longer uses it) |
| `arcanet-node rebalance [--dry-run] [--limit N]` | Rebalance local shards across 4 nodes: push shards not assigned to this node and delete local copies after confirmation (this node keeps about 1/4) |
| `arcanet-node diagnostics [--output <FILE>]` | Output local diagnostics JSON (version, PeerId, Vault/library stats, volunteer attribution config; no private key) for test reports/log export |
| `arcanet-node api` | Start only the local HTTP/SSE API (`run` also starts it automatically; default `127.0.0.1:17420`, see `api.bind`) |

Common configuration keys (see `config show` for all):

| Key | Description |
| --- | --- |
| `identity.data_dir` | Data directory (`identity.key`, `vault/`, `manifests/`) |
| `network.mode` | `peer` or `relay` |
| `network.port` / `network.quota_bytes` | Listen port / Vault quota (default 5 GiB, minimum 1 GiB; relay mode stores no books and only keeps identity.key and seen_peers.json) |
| `network.public_ip` | Public IPv4/IPv6/domain for relay mode |
| `network.bootstraps` | Bootstrap/relay Multiaddr list for peer mode |
| `network.dial_peer` | Optional direct-dial accelerator; when unset, peers discover each other through bootstraps + Kademlia |
| `tasks.upload_targets` | Default upload storage node PeerId list (ordinary peers only; relays are automatically excluded and reject storage requests) |
| `tasks.manifest_dir` | Manifest directory relative to `data_dir` (default `manifests`) |
| `tasks.max_file_size_mb` | Desktop/API single-file size limit in MiB (`0` = unlimited) |
| `api.bind` / `ui.language` / `ui.theme` / `ui.close_to_tray` | Local daemon API bind address and desktop UI/tray settings |
| `system.auto_start` | Start the desktop client minimized to tray on OS login |
| `ledger.enabled` / `ledger.*` | Arca Credit testnet ledger switch (`faucet_claimed`, lottery intervals, limits) |
| `volunteer.display_name` / `volunteer.consent_attribution` | Volunteer attribution display name (pseudonym allowed) and consent switch |
| `log.level` | Log level |

`run/upload/download/lookup` support temporary config overrides via `--data-dir`, `--port`, `--quota-bytes`, `--public-ip`, `--bootstrap`, `--dial-peer`; `RUST_LOG` overrides log filtering.

## Building from Source

Requires Rust **1.93 or newer** ([install rustup](https://rustup.rs)).

```bash
git clone https://github.com/AncientTree/ArcaNet.git
cd ArcaNet
cargo build --release -p arcanet-node -p arcanet-desktop
```

Artifacts are `target/release/arcanet-node` and `target/release/arcanet-desktop` (`.exe` on Windows). The desktop client must be placed in the same directory as `arcanet-node` (or set `ARCANET_NODE_BIN`).

### macOS

Install Xcode Command Line Tools (`xcode-select --install`; GPUI depends on system frameworks) and Rust 1.93+. Then:

```bash
cargo build --release -p arcanet-node -p arcanet-desktop
open target/release/arcanet-desktop    # or run ./target/release/arcanet-desktop directly
```

- Build natively on each architecture: Apple Silicon and Intel produce `aarch64-apple-darwin` / `x86_64-apple-darwin` artifacts respectively.
- The desktop client manages the sibling `arcanet-node` executable; when launching the binary directly from Finder, keep both in the same directory, or use the `ArcaNet.app` produced by the packaging script (both binaries live in `Contents/MacOS/`).
- macOS default configuration and data are under `~/Library/Application Support/ArcaNet/`; the Settings "Choose Folder…" button invokes the native folder picker and creates `arcanet-data` in the selected directory.
- Unsigned/unnotarized `.app` bundles may be blocked by Gatekeeper on first launch: right-click `ArcaNet.app` → Open, or run `xattr -dr com.apple.quarantine ArcaNet.app`.
- If the system firewall prompts for incoming connections, allow `arcanet-node` (TCP/UDP 61216, or your configured `network.port`).

## Packaging and Release

Local packaging scripts produce archives named with the target triple and checksums (under `dist/`):

```powershell
.\scripts\package-windows.ps1          # add -SkipBuild to skip compilation
```

The Windows script produces one archive per platform:

- `dist/arcanet-<version>-<target>.zip`: desktop + sibling `arcanet-node` binaries (the GUI-managed daemon requires the sibling node)

```bash
./scripts/package.sh                   # Linux / WSL; SKIP_BUILD=1 skips compilation
```

The Linux script produces `dist/arcanet-<version>-<triple>.tar.gz` (node CLI/daemon + docs).

On a macOS host:

```bash
chmod +x scripts/package-macos.sh
./scripts/package-macos.sh             # SKIP_BUILD=1 skips compilation
```

The macOS script produces `dist/arcanet-<version>-<triple>.tar.gz` containing `ArcaNet.app` (desktop + sibling `arcanet-node`, with an optional ad-hoc `codesign`) and docs.

## Roadmap

| Milestone | Name | Scope | Status |
| --- | --- | --- | --- |
| **M1** | Multi-node online & NAT traversal | Relays, DCUtR, four-node integration | ✅ Released `v0.1.0-alpha` |
| **M2** | Sharded storage & P2P transfer | Encryption, Reed-Solomon erasure coding, Vault, shard upload/download | ✅ Released `v0.2.0-alpha` |
| **M3** | Unified config + Canonical encoding v1 + migration/import | `config.toml`, Canonical Profile v1, ATor pack `import`, `migrate`, MD5 capability-addressed download and encrypted Manifest replication; relays store no books; daemon task API | ✅ Implemented (`0.3.5`–`0.3.10-alpha`) |
| **M4** | Desktop UI (GPUI Kit) & Testnet Ledger | Dashboard/local library/download/upload+import/Rebalance/Arca Credit/settings/diagnostics, managed daemon, tray/single-instance/auto-start, live peer status; remaining: i18n polish, volunteer onboarding | 🚧 In progress (core desktop & ledger implemented) |
| **M5** | External search bridge (built-in FTS5 index cancelled) | Search with Swarmholler and other external tools, then use their confirmed `md5` with `download md5:<hex>`; ArcaNet focuses on hash-addressed P2P storage and distribution; local `list`/Library manages only local books | Adjusted plan |

## Project Structure

```text
ArcaNet/
├── apps/
│   ├── arcanet-node/          # Unified binary entry (run/upload/download/lookup/list/import/rebalance/migrate/ledger/probe/diagnostics/config)
│   ├── arcanet-gpui-spike/    # GPUI Kit technical spike (not a default member)
│   └── arcanet-desktop/       # GPUI desktop client (M4, managed daemon + Dashboard + Arca Credit)
├── crates/
│   ├── arcanet-api/           # Local Axum HTTP/SSE API (status, task submission, library/lookup, ledger)
│   ├── arcanet-config/        # Shared config.toml schema for CLI/daemon/desktop
│   ├── arcanet-core/          # Deterministic encryption, adaptive RS erasure coding, Canonical Manifest, PaymentProvider
│   ├── arcanet-import/        # ATor / Anna's Archive pack & metadata importer
│   ├── arcanet-ledger/        # Arca Credit (ARC) integer ledger, rewards, escrow settlement & vesting
│   ├── arcanet-storage/       # Local shard vault (5 GiB quota, O(1) .stats.json/.index, LRU, hash buckets)
│   └── arcanet-p2p/           # libp2p network layer (QUIC/TCP/Kademlia/Relay/DCUtR/chunk/ledger protocols)
├── docs/
│   ├── management/                    # Development documentation suite (requirements/design/UI/tests/tracking/deployment)
│   ├── 后续策划-统一配置与迁移检索.md   # M3/M4/M5 planning
│   ├── M1-四节点联调调试文档.md
│   ├── M2-四节点分片传输调试文档.md
│   └── 第一期第一轮测试指南.md
├── tests/                         # Test case matrix and automation script
├── scripts/                   # Packaging scripts
├── 设计文档.md
├── CHANGELOG.md
└── Cargo.toml
```

## Documentation

- [Development documentation suite (中文)](docs/management/README.md) — requirements, technical design, UI design, test matrix, progress tracking, deployment, privacy/audit/architecture/storage-node design
- [Test case matrix](tests/test_cases.md) / [Automation script](tests/run_tests.py)
- [Design document (SDD v0.1)](设计文档.md)
- [Development log](docs/开发日志.md)
- [Planning: unified config, canonical encoding, migration import and search](docs/后续策划-统一配置与迁移检索.md)
- [M1 four-node integration guide](docs/M1-四节点联调调试文档.md)
- [M2 four-node sharded transfer guide](docs/M2-四节点分片传输调试文档.md)
- [Changelog](CHANGELOG.md)

## License

This project is dual-licensed; choose either:

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)
