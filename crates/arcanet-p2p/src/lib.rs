pub mod chunk;
pub mod ledger_protocol;
pub mod manifest_store;
pub mod placement;

use anyhow::{bail, Context, Result};
use arcanet_core::{
    chunk_id_of, decode_book, encode_book, lookup_key_hex_for_md5, md5_hex, normalize_md5,
    open_manifest_blob, seal_manifest_blob, BookMetadata, Chunk, ChunkRequest, CoreManifest,
    ManifestEnvelope, PaymentProvider, ZeroCostPaymentProvider,
};
pub use arcanet_import::ImportOptions;
use arcanet_storage::Vault;
use futures::StreamExt;
use ledger_protocol::{LedgerBehaviour, LedgerRequest, LedgerResponse};
use libp2p::{
    autonat, dcutr, identify,
    identity::Keypair,
    kad,
    multiaddr::Protocol,
    noise, ping, relay,
    request_response::{self, OutboundRequestId},
    swarm::{dial_opts::DialOpts, NetworkBehaviour, Swarm, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId, StreamProtocol, SwarmBuilder,
};
use manifest_store::ManifestStore;

pub struct LedgerCommand {
    pub request: LedgerRequest,
    pub reply: std::sync::mpsc::Sender<LedgerResponse>,
}

static LEDGER_COMMAND_TX: OnceLock<Mutex<std::sync::mpsc::Sender<LedgerCommand>>> = OnceLock::new();

/// Send a ledger request through the running peer node to its connected relay.
/// Intended for local API/CLI/GUI integration.
pub fn send_ledger_command(request: LedgerRequest) -> Result<LedgerResponse, String> {
    let tx = LEDGER_COMMAND_TX.get().ok_or("ledger client not running")?;
    let tx = tx
        .lock()
        .map_err(|_| "ledger command lock poisoned")?
        .clone();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    tx.send(LedgerCommand {
        request,
        reply: reply_tx,
    })
    .map_err(|_| "ledger client channel closed".to_string())?;
    reply_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|_| "ledger request timed out".to_string())
}

/// Verify the relay Ed25519 signature carried by a Checkpoint response.
pub fn verify_checkpoint_signature(response: &LedgerResponse) -> bool {
    let LedgerResponse::Checkpoint {
        network_id,
        genesis_hash,
        seq,
        hash,
        relay,
        relay_signature,
    } = response
    else {
        return false;
    };
    let Ok(relay_peer) = relay.parse::<PeerId>() else {
        return false;
    };
    let Some(public_key) = peer_public_key(&relay_peer) else {
        return false;
    };
    let payload = ledger_protocol::checkpoint_payload(network_id, genesis_hash, *seq, hash);
    public_key.verify(&payload, relay_signature)
}

fn sign_checkpoint_response(
    response: LedgerResponse,
    keypair: &Keypair,
    relay_peer: &PeerId,
) -> LedgerResponse {
    match response {
        LedgerResponse::Checkpoint {
            network_id,
            genesis_hash,
            seq,
            hash,
            ..
        } => {
            let payload =
                ledger_protocol::checkpoint_payload(&network_id, &genesis_hash, seq, &hash);
            LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq,
                hash,
                relay: relay_peer.to_string(),
                relay_signature: keypair.sign(&payload).unwrap_or_default(),
            }
        }
        other => other,
    }
}
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{debug, error, info, warn};

pub use chunk::{
    ChunkBehaviour, ChunkCodec, ChunkProtocolRequest, ChunkProtocolResponse, CHUNK_PROTOCOL,
};

const PROTO_ID: &str = "/arcanet/id/0.1.0";
const PROTO_KAD: &str = "/arcanet/kad/0.1.0";

/// Relay circuit limits: the libp2p default (128 KiB per circuit) is too small
/// for 2 MiB chunk transfers, so raise both the byte budget and duration.
pub const RELAY_MAX_CIRCUIT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
pub const RELAY_MAX_CIRCUIT_DURATION: Duration = Duration::from_secs(10 * 60);

/// Retry interval for peer network maintenance (M1 behavior).
const NETWORK_RETRY_INTERVAL: Duration = Duration::from_secs(15);
/// Daemon heartbeat interval used to detect suspend/resume time jumps.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// A positive wall-clock gap above this threshold triggers relay recovery.
const SLEEP_WAKE_GAP_THRESHOLD: Duration = Duration::from_secs(25);

/// Returns the positive wall-clock gap when it exceeds the suspend threshold.
/// Clock rollback (`Err`) returns `None` so callers only reset their baseline.
fn sleep_wake_gap(last: SystemTime, now: SystemTime) -> Option<Duration> {
    now.duration_since(last)
        .ok()
        .filter(|elapsed| *elapsed > SLEEP_WAKE_GAP_THRESHOLD)
}
/// Task state machine tick.
const TASK_TICK: Duration = Duration::from_secs(2);
/// Maximum send attempts per chunk before an upload fails.
const MAX_ATTEMPTS: u32 = 30;
/// Maximum concurrent outbound chunk fetches during download.
const MAX_INFLIGHT_FETCH: usize = 16;
/// Abort a download if no new chunk has been collected for this long.
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Retry manifest requests to a peer after this long.
const MANIFEST_REQUEST_RETRY: Duration = Duration::from_secs(5);
/// Abort MD5 manifest resolution when no provider answers in this window.
const MANIFEST_RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Repeat DHT provider lookup while resolving a manifest.
const MANIFEST_PROVIDER_RETRY: Duration = Duration::from_secs(10);
/// One-shot upload/rebalance tasks give up waiting for peers after this long.
const ONE_SHOT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct UploadOptions {
    pub file: PathBuf,
    pub title: String,
    pub author: String,
    pub manifest_out: Option<PathBuf>,
    /// Canonical manifest store directory (e.g. `<data-dir>/manifests`).
    /// The envelope is always saved as `<dir>/<book_id>.json` for local lookup.
    pub manifest_store_dir: Option<PathBuf>,
    pub targets: Vec<PeerId>,
    /// If true, encode and store all chunks + manifest locally without
    /// distributing to other storage nodes (works with a single online node).
    pub local_only: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub manifest: PathBuf,
    pub output: PathBuf,
}

/// Resolve a manifest from its MD5 alias via the network, then download.
#[derive(Debug, Clone)]
pub struct DownloadByMd5Options {
    pub md5: String,
    pub output: PathBuf,
}

/// Local directories used for encrypted manifest blobs and plain manifests.
#[derive(Debug, Clone)]
pub struct ManifestPaths {
    pub store_dir: PathBuf,
    pub manifests_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RebalanceOptions {
    pub manifests_dir: PathBuf,
    pub dry_run: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    /// How long to wait for bootstrap/relay connections before reporting.
    pub wait_secs: u64,
}

/// Import task options: local-only import or import followed by network rebalance.
#[derive(Debug, Clone)]
pub struct ImportTaskOptions {
    pub import: ImportOptions,
    pub share: bool,
}

#[derive(Debug, Clone)]
pub enum PeerTask {
    Upload(UploadOptions),
    /// Upload several files one after another (GUI multi-select).
    UploadBatch(Vec<UploadOptions>),
    Download(DownloadOptions),
    DownloadByMd5(DownloadByMd5Options),
    Rebalance(RebalanceOptions),
    Import(ImportTaskOptions),
    Probe(ProbeOptions),
}

/// Live progress of a long-running task (currently AA pack import).
#[derive(Debug, Clone, Serialize, Default)]
pub struct TaskProgress {
    pub phase: String,
    pub current: usize,
    pub total: usize,
    pub imported: usize,
    pub failed: usize,
    pub skipped_existing: usize,
    pub skipped_large: usize,
    pub skipped_quota: usize,
    pub current_file: Option<String>,
}

impl From<arcanet_import::ImportProgress> for TaskProgress {
    fn from(p: arcanet_import::ImportProgress) -> Self {
        Self {
            phase: p.phase.to_string(),
            current: p.current,
            total: p.total,
            imported: p.imported,
            failed: p.failed,
            skipped_existing: p.skipped_existing,
            skipped_large: p.skipped_large,
            skipped_quota: p.skipped_quota,
            current_file: p.current_file,
        }
    }
}

/// Live connection snapshot for the GUI Dashboard.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PeerSnapshot {
    pub peer_id: String,
    pub is_relay: bool,
    pub is_bootstrap: bool,
    pub rtt_ms: Option<u64>,
    /// True when the current connection goes through a relay circuit.
    pub via_relay: bool,
}

/// Status shared between the long-running peer loop and the local HTTP API.
#[derive(Debug, Clone, Serialize, Default)]
pub struct DaemonStatus {
    pub running: bool,
    pub peer_id: String,
    pub connected_peers: Vec<PeerSnapshot>,
    pub online_peers: usize,
    pub online_relays: usize,
    pub current_task: Option<String>,
    pub last_result: Option<String>,
    /// Incremented whenever a task finishes/fails so the GUI can detect
    /// repeated identical result messages.
    pub last_result_seq: u64,
    /// Present while an import/upload task is making measurable progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_progress: Option<TaskProgress>,
    /// Cached vault totals maintained by the owning node (not serialized in
    /// the daemon object; the status endpoint surfaces them under `vault`).
    #[serde(skip)]
    pub vault_chunk_count: Option<usize>,
    #[serde(skip)]
    pub vault_usage_bytes: Option<u64>,
}

/// Control handle used by `arcanet-node run` to accept GUI/API tasks.
pub struct PeerControl {
    pub task_rx: UnboundedReceiver<PeerTask>,
    pub status: Arc<Mutex<DaemonStatus>>,
}

/// How a peer node starts: one-shot CLI task or long-running daemon.
pub enum PeerRunMode {
    OneShot(PeerTask),
    Daemon(PeerControl),
}

fn task_label(task: &PeerTask) -> String {
    match task {
        PeerTask::Upload(opts) if opts.local_only => {
            format!("本地导入 {}", opts.file.display())
        }
        PeerTask::Upload(opts) => format!("上传 {}", opts.file.display()),
        PeerTask::UploadBatch(items) if items.iter().all(|o| o.local_only) => {
            format!("本地导入 {} 个文件", items.len())
        }
        PeerTask::UploadBatch(items) => format!("上传 {} 个文件", items.len()),
        PeerTask::Download(opts) => format!("下载 {}", opts.manifest.display()),
        PeerTask::DownloadByMd5(opts) => format!("下载 md5:{}", opts.md5),
        PeerTask::Rebalance(opts) => {
            if opts.dry_run {
                "Rebalance 预览".to_string()
            } else {
                "Rebalance 执行".to_string()
            }
        }
        PeerTask::Import(opts) => {
            if opts.share {
                format!("导入并分发 {}", opts.import.path.display())
            } else {
                format!("导入 {}", opts.import.path.display())
            }
        }
        PeerTask::Probe(opts) => format!("探测中继 ({}s)", opts.wait_secs),
    }
}

/// 加载或生成持久化节点密钥，保证重启后 PeerId 不变
pub fn load_or_generate_keypair(path: &Path) -> Result<Keypair> {
    if path.exists() {
        let bytes = fs::read(path)?;
        Ok(Keypair::from_protobuf_encoding(&bytes)?)
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let kp = Keypair::generate_ed25519();
        fs::write(path, kp.to_protobuf_encoding()?)?;
        Ok(kp)
    }
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn default_manifest_path(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", file.display()))
}

fn announce_chunk(kad: &mut kad::Behaviour<kad::store::MemoryStore>, chunk_id: &str) {
    let key = kad::RecordKey::new(&chunk_id.as_bytes());
    if let Err(e) = kad.start_providing(key) {
        warn!("[Provider] 公告分片 {} 失败: {}", short_id(chunk_id), e);
    }
}

fn stop_announce_chunk(kad: &mut kad::Behaviour<kad::store::MemoryStore>, chunk_id: &str) {
    let key = kad::RecordKey::new(&chunk_id.as_bytes());
    kad.stop_providing(&key);
}

fn is_chunk_filename(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Lazily walks vault bucket directories so provider announcements never load
/// all chunk IDs into memory at once.
struct VaultProviderFeed {
    buckets: Vec<PathBuf>,
    next_bucket: usize,
    current: Option<fs::ReadDir>,
}

impl VaultProviderFeed {
    fn new(vault: &Vault) -> Self {
        let mut buckets = Vec::new();
        if let Ok(rd) = fs::read_dir(vault.root()) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let valid = entry.file_name().to_str().is_some_and(|name| {
                    name.len() == 2
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                });
                if valid {
                    buckets.push(path);
                }
            }
        }
        buckets.sort();
        Self {
            buckets,
            next_bucket: 0,
            current: None,
        }
    }

    fn fill(&mut self, queue: &mut std::collections::VecDeque<String>, limit: usize) -> usize {
        let mut added = 0usize;
        while added < limit {
            if self.current.is_none() {
                let Some(path) = self.buckets.get(self.next_bucket) else {
                    break;
                };
                self.next_bucket += 1;
                self.current = fs::read_dir(path).ok();
                if self.current.is_none() {
                    continue;
                }
            }
            let mut bucket_done = false;
            while added < limit {
                let Some(entry) = self.current.as_mut().and_then(|rd| rd.next()) else {
                    bucket_done = true;
                    break;
                };
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_chunk_filename(name) {
                    queue.push_back(name.to_string());
                    added += 1;
                }
            }
            if bucket_done {
                self.current = None;
            }
        }
        added
    }
}

fn announce_manifest(kad: &mut kad::Behaviour<kad::store::MemoryStore>, lookup_key: &str) {
    let key = kad::RecordKey::new(&lookup_key.as_bytes());
    if let Err(e) = kad.start_providing(key) {
        warn!("[Manifest] 公告 {} 失败: {}", short_id(lookup_key), e);
    }
}

/// Scan local manifests, make sure each MD5 manifest has a locally stored
/// encrypted blob, and queue its lookup key for throttled provider announcement.
fn prepare_local_manifest_providers(
    manifest_dir: &Path,
    store: &ManifestStore,
    queue: &mut std::collections::VecDeque<String>,
) -> usize {
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return 0;
    };
    let mut published = 0usize;
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(json) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&json) else {
            continue;
        };
        if envelope.metadata.md5.is_none() {
            continue;
        }
        let Ok(sealed) = seal_manifest_blob(&envelope) else {
            warn!("[Manifest] 加密 {} 的 Manifest 失败", path.display());
            continue;
        };
        if !store.contains(&sealed.lookup_key).unwrap_or(false) {
            if let Err(e) = store.put(&sealed.lookup_key, &sealed.blob) {
                warn!(
                    "[Manifest] 存储 {} 的加密 Manifest 失败: {}",
                    short_id(&sealed.lookup_key),
                    e
                );
                continue;
            }
        }
        queue.push_back(sealed.lookup_key);
        published += 1;
    }
    published
}

/// 1. 公网 VPS 引导 + 中继节点行为
#[derive(NetworkBehaviour)]
pub struct RelayBehaviour {
    pub relay: relay::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub kademlia: kad::Behaviour<kad::store::MemoryStore>,
    pub autonat: autonat::Behaviour,
    pub chunk: ChunkBehaviour,
    pub ledger: LedgerBehaviour,
}

/// Serves a chunk protocol request from the local vault and manifest blob store.
fn handle_chunk_request(
    vault: &Vault,
    manifests: &ManifestStore,
    peer: PeerId,
    request: ChunkProtocolRequest,
) -> ChunkProtocolResponse {
    match request {
        ChunkProtocolRequest::Get(req) => match vault.get_chunk(&req.chunk_id) {
            Ok(Some(data)) => {
                info!(
                    "[Chunk] 发送分片 {} ({} 字节) -> {}",
                    short_id(&req.chunk_id),
                    data.len(),
                    peer
                );
                ChunkProtocolResponse::Chunk {
                    chunk_id: req.chunk_id,
                    data,
                }
            }
            Ok(None) => {
                info!(
                    "[Chunk] 未找到分片 {} (请求方 {})",
                    short_id(&req.chunk_id),
                    peer
                );
                ChunkProtocolResponse::NotFound {
                    chunk_id: req.chunk_id,
                }
            }
            Err(e) => {
                warn!(
                    "[Chunk] 读取本地分片 {} 失败 (请求方 {}): {}",
                    short_id(&req.chunk_id),
                    peer,
                    e
                );
                ChunkProtocolResponse::Error {
                    message: e.to_string(),
                }
            }
        },
        ChunkProtocolRequest::Put {
            chunk_id,
            data,
            voucher: _,
        } => match vault.put_chunk(&chunk_id, &data) {
            Ok(()) => {
                info!(
                    "[Chunk] 已存储分片 {} ({} 字节) <- {}",
                    short_id(&chunk_id),
                    data.len(),
                    peer
                );
                ChunkProtocolResponse::Stored { chunk_id }
            }
            Err(e) => {
                warn!(
                    "[Chunk] 存储分片 {} 失败 (来自 {}): {}",
                    short_id(&chunk_id),
                    peer,
                    e
                );
                ChunkProtocolResponse::Error {
                    message: e.to_string(),
                }
            }
        },
        ChunkProtocolRequest::GetManifest {
            lookup_key,
            voucher: _,
        } => match manifests.get(&lookup_key) {
            Ok(Some(blob)) => {
                info!(
                    "[Manifest] 发送加密 Manifest {} ({} 字节) -> {}",
                    short_id(&lookup_key),
                    blob.len(),
                    peer
                );
                ChunkProtocolResponse::ManifestBlob { lookup_key, blob }
            }
            Ok(None) => {
                info!(
                    "[Manifest] 未找到加密 Manifest {} (请求方 {})",
                    short_id(&lookup_key),
                    peer
                );
                ChunkProtocolResponse::ManifestNotFound { lookup_key }
            }
            Err(e) => {
                warn!(
                    "[Manifest] 读取加密 Manifest {} 失败 (请求方 {}): {}",
                    short_id(&lookup_key),
                    peer,
                    e
                );
                ChunkProtocolResponse::Error {
                    message: e.to_string(),
                }
            }
        },
        ChunkProtocolRequest::PutManifest {
            lookup_key,
            blob,
            voucher: _,
        } => match manifests.put(&lookup_key, &blob) {
            Ok(()) => {
                info!(
                    "[Manifest] 已存储加密 Manifest {} ({} 字节) <- {}",
                    short_id(&lookup_key),
                    blob.len(),
                    peer
                );
                ChunkProtocolResponse::ManifestStored { lookup_key }
            }
            Err(e) => {
                warn!(
                    "[Manifest] 存储加密 Manifest {} 失败 (来自 {}): {}",
                    short_id(&lookup_key),
                    peer,
                    e
                );
                ChunkProtocolResponse::Error {
                    message: e.to_string(),
                }
            }
        },
    }
}

fn response_summary(response: &ChunkProtocolResponse) -> String {
    match response {
        ChunkProtocolResponse::Chunk { chunk_id, data } => {
            format!("Chunk({}, {} bytes)", short_id(chunk_id), data.len())
        }
        ChunkProtocolResponse::Stored { chunk_id } => format!("Stored({})", short_id(chunk_id)),
        ChunkProtocolResponse::NotFound { chunk_id } => format!("NotFound({})", short_id(chunk_id)),
        ChunkProtocolResponse::ManifestBlob { lookup_key, blob } => format!(
            "ManifestBlob({}, {} bytes)",
            short_id(lookup_key),
            blob.len()
        ),
        ChunkProtocolResponse::ManifestStored { lookup_key } => {
            format!("ManifestStored({})", short_id(lookup_key))
        }
        ChunkProtocolResponse::ManifestNotFound { lookup_key } => {
            format!("ManifestNotFound({})", short_id(lookup_key))
        }
        ChunkProtocolResponse::Error { message } => format!("Error({message})"),
    }
}

pub async fn run_relay_node(
    keypair: Keypair,
    port: u16,
    public_ip: Option<String>,
    data_dir: PathBuf,
    ledger_config: arcanet_config::LedgerConfig,
) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
    let relay_keypair = keypair.clone();
    info!("=== ArcaNet Relay/Bootstrap Node ===");
    info!("Local PeerId: {}", local_peer_id);

    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_quic()
        .with_dns()?
        .with_behaviour(|kp| {
            let pid = PeerId::from(kp.public());
            let mut kad_cfg = kad::Config::new(StreamProtocol::new(PROTO_KAD));
            kad_cfg.set_query_timeout(Duration::from_secs(60));
            let kademlia =
                kad::Behaviour::with_config(pid, kad::store::MemoryStore::new(pid), kad_cfg);

            let relay_cfg = relay::Config {
                max_circuit_bytes: RELAY_MAX_CIRCUIT_BYTES,
                max_circuit_duration: RELAY_MAX_CIRCUIT_DURATION,
                ..Default::default()
            };

            RelayBehaviour {
                relay: relay::Behaviour::new(pid, relay_cfg),
                identify: identify::Behaviour::new(
                    identify::Config::new(PROTO_ID.into(), kp.public())
                        .with_agent_version(relay_agent_version()),
                ),
                ping: ping::Behaviour::new(
                    ping::Config::new().with_interval(Duration::from_secs(15)),
                ),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
                chunk: chunk::chunk_behaviour(),
                ledger: ledger_protocol::ledger_behaviour(),
            }
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    swarm
        .behaviour_mut()
        .kademlia
        .set_mode(Some(kad::Mode::Server));

    // 同时监听 QUIC (UDP) 和 TCP
    swarm.listen_on(format!("/ip4/0.0.0.0/udp/{}/quic-v1", port).parse()?)?;
    swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{}", port).parse()?)?;

    if let Some(ip) = public_ip {
        // Accept an IPv4 address, an IPv6 address or a DNS name (announced as /dns4).
        let host = if let Ok(v4) = ip.parse::<std::net::Ipv4Addr>() {
            format!("/ip4/{v4}")
        } else if let Ok(v6) = ip.parse::<std::net::Ipv6Addr>() {
            format!("/ip6/{v6}")
        } else {
            if ip.is_empty() || ip.chars().any(|c| c.is_whitespace() || c == '/') {
                bail!("--public-ip 必须是 IPv4、IPv6 或域名，收到: {ip}");
            }
            format!("/dns4/{ip}")
        };
        let quic_ext: Multiaddr = format!("{host}/udp/{port}/quic-v1").parse()?;
        let tcp_ext: Multiaddr = format!("{host}/tcp/{port}").parse()?;
        swarm.add_external_address(quic_ext.clone());
        swarm.add_external_address(tcp_ext.clone());
        info!("Bootstrap Addr (QUIC): {}/p2p/{}", quic_ext, local_peer_id);
        info!("Bootstrap Addr (TCP):  {}/p2p/{}", tcp_ext, local_peer_id);
    }

    let seen_peers_path = data_dir.join("seen_peers.json");
    let mut seen_peers = load_seen_peers(&seen_peers_path);
    let mut peer_addrs: HashMap<PeerId, Multiaddr> = HashMap::new();
    let ledger_path = data_dir.join("ledger").join("state.json");
    let mut ledger_engine: Option<arcanet_ledger::LedgerEngine> = if ledger_config.enabled {
        let mut params = arcanet_ledger::ArcParams::testnet();
        params.network_id = ledger_config.network_id.clone();
        params.storage_challenge_interval_hours = ledger_config.storage_challenge_interval_hours;
        params.download_timeout_secs = ledger_config.download_timeout_secs;
        params.online_interval_min_secs = ledger_config.online_interval_min_secs;
        params.online_interval_max_secs = ledger_config.online_interval_max_secs;
        params.faucet_units = ledger_config.faucet_amount_units;
        params.online_daily_expected_units = ledger_config.online_daily_expected_units;
        params.online_daily_cap_units = ledger_config.online_daily_cap_units;
        params.storage_daily_expected_per_1000mb_units =
            ledger_config.storage_daily_expected_per_1000mb_units;
        params.storage_daily_cap_units = ledger_config.storage_daily_cap_units;
        params.transfer_tax_percent = ledger_config.transfer_tax_percent;
        params.transfer_min_interval_slots = ledger_config.transfer_min_interval_slots;
        params.transfer_daily_limit_units = ledger_config.transfer_daily_limit_units;
        params.transfer_min_account_age_slots = ledger_config.transfer_min_account_age_slots;
        params
            .validate()
            .map_err(|e| anyhow::anyhow!("invalid ledger params: {e}"))?;
        let runtime_params = params.clone();
        let mut engine = match arcanet_ledger::LedgerEngine::load(&ledger_path) {
            Ok(Some(mut engine)) => {
                // Config changes (reward interval, caps, taxes, ...) must apply
                // to an existing persisted ledger without resetting its state.
                apply_runtime_ledger_params(&mut engine, runtime_params);
                engine
            }
            Ok(None) => {
                let seed = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(1);
                let engine = arcanet_ledger::LedgerEngine::new(params, seed)
                    .map_err(|e| anyhow::anyhow!("init ledger failed: {e}"))?;
                if let Err(e) = engine.save(&ledger_path) {
                    warn!("[Ledger] 初始化账本持久化失败: {e}");
                }
                engine
            }
            Err(e) => {
                warn!("[Ledger] 读取账本失败，重建测试网账本: {e}");
                arcanet_ledger::LedgerEngine::new(
                    params,
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(1),
                )
                .map_err(|e| anyhow::anyhow!("init ledger failed: {e}"))?
            }
        };
        if !ledger_config.catalog_path.trim().is_empty() {
            let path = resolve_data_path(&data_dir, &ledger_config.catalog_path);
            match load_catalog_snapshot(&path) {
                Ok(snapshot) => {
                    info!(
                        "[Ledger] 已加载目录快照 {} 条: {}",
                        snapshot.len(),
                        path.display()
                    );
                    engine.set_catalog(snapshot);
                }
                Err(e) => warn!("[Ledger] 加载目录快照失败 {}: {e}", path.display()),
            }
        }
        if !ledger_config.manifests_path.trim().is_empty() {
            let path = resolve_data_path(&data_dir, &ledger_config.manifests_path);
            match load_manifest_registry(&path) {
                Ok(manifests) => {
                    let count = manifests.len();
                    for (manifest_id, manifest) in manifests {
                        engine.register_manifest(&manifest_id, manifest);
                    }
                    info!(
                        "[Ledger] 已加载合法 Manifest 白名单 {} 条: {}",
                        count,
                        path.display()
                    );
                }
                Err(e) => warn!("[Ledger] 加载 Manifest 白名单失败 {}: {e}", path.display()),
            }
        }
        let relay_slot = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() / 300)
            .unwrap_or(0);
        engine.register_account(&local_peer_id.to_string(), true, relay_slot);
        let _ = engine.save(&ledger_path);
        Some(engine)
    } else {
        None
    };
    if let Some(engine) = &ledger_engine {
        info!(
            "[Relay] 仅中继/发现模式，不存储书籍分片或 Manifest；已记录 {} 个见过 PeerId；账本网络={} genesis={} mode={} online_interval={}-{}s",
            seen_peers.len(),
            engine.network_id,
            short_id(&engine.genesis_hash),
            if ledger_config.allow_single_relay { "single-relay-testnet" } else { "ledger-enabled" },
            engine.params.online_interval_min_secs,
            engine.params.online_interval_max_secs,
        );
    } else {
        info!(
            "[Relay] 仅中继/发现模式，不存储书籍分片或 Manifest；已记录 {} 个见过 PeerId；账本未启用",
            seen_peers.len()
        );
    }
    let mut ledger_challenges: HashMap<String, PendingStorageChallenge> = HashMap::new();
    let mut ledger_tick = tokio::time::interval(Duration::from_secs(1));
    let initial_interval = ledger_engine
        .as_ref()
        .map(|engine| {
            arcanet_ledger::next_online_interval_secs(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(1),
                &engine.params,
            )
        })
        .unwrap_or(1800);
    let mut next_online_due = Instant::now() + Duration::from_secs(initial_interval);
    let mut next_storage_due = Instant::now() + Duration::from_secs(3600);
    let mut next_vesting_due = Instant::now() + Duration::from_secs(60);
    let mut next_download_timeout_due = Instant::now() + Duration::from_secs(60);
    let (relay_cmd_tx, relay_cmd_rx) = std::sync::mpsc::channel::<LedgerCommand>();
    let _ = LEDGER_COMMAND_TX.set(Mutex::new(relay_cmd_tx));
    let mut relay_cmd_tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            event = swarm.select_next_some() => {
                match event {
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on {}/p2p/{}", address, local_peer_id);
            }
            SwarmEvent::ConnectionEstablished {
                peer_id, endpoint, ..
            } => {
                info!(
                    "[Connected] Peer={} via {:?}",
                    peer_id,
                    endpoint.get_remote_address()
                );
                peer_addrs.insert(peer_id, endpoint.get_remote_address().clone());
                mark_seen_peer(&mut seen_peers, peer_id, None, &[]);
                save_seen_peers(&seen_peers_path, &seen_peers);
            }
            SwarmEvent::ConnectionClosed { peer_id, cause, .. } => {
                peer_addrs.remove(&peer_id);
                if let Some(engine) = ledger_engine.as_mut() {
                    engine.abort_inventory_upload(&peer_id.to_string());
                }
                info!("[Disconnected] Peer={} cause={:?}", peer_id, cause);
            }
            SwarmEvent::Behaviour(RelayBehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            })) => {
                mark_seen_peer(
                    &mut seen_peers,
                    peer_id,
                    Some(&info.agent_version),
                    &info.listen_addrs,
                );
                save_seen_peers(&seen_peers_path, &seen_peers);
                let remote = peer_addrs.get(&peer_id);
                let valid_addrs: Vec<Multiaddr> = info
                    .listen_addrs
                    .into_iter()
                    .filter(|addr| allow_listen_addr(remote, addr))
                    .collect();
                for addr in valid_addrs {
                    swarm.behaviour_mut().kademlia.add_address(&peer_id, addr);
                }
            }
            SwarmEvent::Behaviour(RelayBehaviourEvent::Relay(event)) => {
                info!("[Relay Event] {:?}", event);
            }
            SwarmEvent::Behaviour(RelayBehaviourEvent::Chunk(event)) => match event {
                request_response::Event::Message { peer, message } => {
                    if let request_response::Message::Request {
                        request, channel, ..
                    } = message
                    {
                        let response = handle_relay_chunk_request(peer, request);
                        if let Err(e) = swarm.behaviour_mut().chunk.send_response(channel, response)
                        {
                            warn!(
                                "[Chunk] 响应发送失败 peer={} err={:?}",
                                peer,
                                response_summary(&e)
                            );
                        }
                    }
                }
                request_response::Event::OutboundFailure { peer, error, .. } => {
                    warn!("[Chunk] 出站请求失败 peer={} err={}", peer, error);
                }
                request_response::Event::InboundFailure { peer, error, .. } => {
                    warn!("[Chunk] 入站请求失败 peer={} err={}", peer, error);
                }
                request_response::Event::ResponseSent { .. } => {}
            },
            SwarmEvent::Behaviour(RelayBehaviourEvent::Ledger(event)) => match event {
                request_response::Event::Message { peer, message } => {
                    if let request_response::Message::Request {
                        request, channel, ..
                    } = message
                    {
                        let response = match ledger_engine.as_mut() {
                            Some(engine) => handle_ledger_request(
                                peer,
                                request,
                                engine,
                                &mut ledger_challenges,
                                &ledger_path,
                            ),
                            None => LedgerResponse::Error {
                                message: "ledger disabled on this relay".into(),
                            },
                        };
                        let response =
                            sign_checkpoint_response(response, &relay_keypair, &local_peer_id);
                        if let Err(e) = swarm
                            .behaviour_mut()
                            .ledger
                            .send_response(channel, response)
                        {
                            warn!("[Ledger] 响应发送失败 peer={} err={:?}", peer, e);
                        }
                    }
                }
                request_response::Event::OutboundFailure { peer, error, .. } => {
                    warn!("[Ledger] 出站请求失败 peer={} err={}", peer, error);
                }
                request_response::Event::InboundFailure { peer, error, .. } => {
                    warn!("[Ledger] 入站请求失败 peer={} err={}", peer, error);
                }
                request_response::Event::ResponseSent { .. } => {}
            },
            _ => {}
                }
            }
            _ = relay_cmd_tick.tick() => {
                while let Ok(command) = relay_cmd_rx.try_recv() {
                    let response = match ledger_engine.as_mut() {
                        Some(engine) => handle_ledger_request(
                            local_peer_id,
                            command.request,
                            engine,
                            &mut ledger_challenges,
                            &ledger_path,
                        ),
                        None => LedgerResponse::Error {
                            message: "ledger disabled on this relay".into(),
                        },
                    };
                    let response =
                        sign_checkpoint_response(response, &relay_keypair, &local_peer_id);
                    let _ = command.reply.send(response);
                }
            }
            _ = ledger_tick.tick() => {
                ledger_challenges.retain(|_, challenge| {
                    challenge.created.elapsed() < Duration::from_secs(300)
                });
                if let Some(engine) = ledger_engine.as_mut() {
                    let relay_slot = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() / 300)
                        .unwrap_or(0);
                    let local_id = local_peer_id.to_string();
                    engine.register_account(&local_id, true, relay_slot);
                    engine.heartbeat(&local_id, relay_slot);
                    if Instant::now() >= next_online_due {
                        let now = Instant::now();
                        let eligible = engine.online_eligible(relay_slot);
                        let raw_daily = eligible.len() as u128
                            * engine.params.online_daily_expected_units as u128;
                        let seed = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1)
                            ^ relay_slot;
                        if !eligible.is_empty() {
                            match engine.run_online_reward(&eligible, seed, raw_daily) {
                                Ok(plan) => {
                                    let _ = engine.save(&ledger_path);
                                    info!(
                                        "[Ledger] 在线奖励发放完成: eligible={} winners={} prize={} units",
                                        plan.eligible, plan.winners, plan.prize_per_winner_units
                                    );
                                }
                                Err(e) => warn!("[Ledger] 在线奖励发放失败: {e}"),
                            }
                        }
                        let next_seed = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1);
                        next_online_due = now
                            + Duration::from_secs(arcanet_ledger::next_online_interval_secs(
                                next_seed,
                                &engine.params,
                            ));
                    }
                    if Instant::now() >= next_storage_due {
                        let now = Instant::now();
                        let secs = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let hour = secs / 3600;
                        let eligible = engine.eligible_storage_weights(relay_slot, hour);
                        let total_weight: u128 =
                            eligible.iter().map(|(_, w)| *w as u128).sum();
                        let raw_daily = total_weight
                            * engine.params.storage_daily_expected_per_1000mb_units as u128
                            / arcanet_ledger::units::BYTES_PER_1000_MB as u128;
                        let seed = secs ^ 0x5354_4f52;
                        match engine.run_storage_reward(
                            relay_slot,
                            hour,
                            seed,
                            raw_daily,
                        ) {
                            Ok(plan) if plan.atoms > 0 => {
                                let _ = engine.save(&ledger_path);
                                info!(
                                    "[Ledger] 存储奖励完成: eligible={} atoms={} pool={} units",
                                    eligible.len(),
                                    plan.atoms,
                                    plan.pool_units
                                );
                            }
                            Ok(plan) => {
                                info!(
                                    "[Ledger] 存储奖励跳过: eligible={} atoms=0 pool={} units carry={}",
                                    eligible.len(),
                                    plan.pool_units,
                                    plan.carry_units
                                );
                            }
                            Err(e) => warn!("[Ledger] 存储奖励失败: {e}"),
                        }
                        next_storage_due = now + Duration::from_secs(3600);
                    }
                    if Instant::now() >= next_vesting_due {
                        let secs = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let seed = secs ^ 0x5645_5354;
                        let results = engine.process_due_vesting(secs / 3600, seed);
                        if !results.is_empty() {
                            let _ = engine.save(&ledger_path);
                            info!(
                                "[Ledger] 导入 vesting 推进 {} 个批次",
                                results.len()
                            );
                        }
                        next_vesting_due = Instant::now() + Duration::from_secs(60);
                    }
                    if Instant::now() >= next_download_timeout_due {
                        let now_unix = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let results = engine.timeout_expired_downloads(now_unix);
                        let mut changed = false;
                        for (download_id, result) in results {
                            match result {
                                Ok(outcome) => {
                                    changed = true;
                                    info!(
                                        "[Ledger] 下载托管超时结算: download={} burned={} refund={}",
                                        download_id, outcome.burned_units, outcome.refund_units
                                    );
                                }
                                Err(e) => {
                                    warn!("[Ledger] 下载托管超时结算失败 {}: {e}", download_id)
                                }
                            }
                        }
                        if changed {
                            let _ = engine.save(&ledger_path);
                        }
                        next_download_timeout_due = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
        }
    }
}

/// Legacy small inventory used only when the connected relay predates the
/// streaming `InventoryBatch` protocol; capped at 1024 chunks by the old
/// relay's single-request protocol.
fn collect_legacy_ledger_inventory(
    manifest_dir: &Path,
    vault: &Vault,
) -> Vec<arcanet_ledger::InventoryEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&text) else {
            continue;
        };
        for stripe in &envelope.core.stripes {
            for chunk_id in stripe {
                if out.len() >= 1024 {
                    return out;
                }
                if !seen.insert(chunk_id.clone()) {
                    continue;
                }
                if vault.contains(chunk_id).unwrap_or(false) {
                    out.push(arcanet_ledger::InventoryEntry {
                        manifest_id: envelope.manifest_id.clone(),
                        chunk_id: chunk_id.clone(),
                        bytes: 0,
                    });
                }
            }
        }
    }
    out
}

fn inventory_protocol_incompatible(error: &str) -> bool {
    error.contains("Eof")
        || error.contains("enum")
        || error.contains("unknown variant")
        || error.contains("Failed to decode")
}

/// Number of chunk ids per streaming inventory batch (256 KiB payload).
const INVENTORY_BATCH_CHUNKS: usize = 8192;

/// Lazily walks vault buckets and emits raw 32-byte chunk digests, so a large
/// local library can be reported to the relay without loading all chunk ids
/// into memory.
struct VaultInventoryFeed {
    buckets: Vec<PathBuf>,
    next_bucket: usize,
    current: Option<fs::ReadDir>,
    exhausted: bool,
}

impl VaultInventoryFeed {
    fn new(vault: &Vault) -> Self {
        let mut buckets = Vec::new();
        if let Ok(rd) = fs::read_dir(vault.root()) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let valid = entry.file_name().to_str().is_some_and(|name| {
                    name.len() == 2
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                });
                if valid {
                    buckets.push(path);
                }
            }
        }
        buckets.sort();
        let exhausted = buckets.is_empty();
        Self {
            buckets,
            next_bucket: 0,
            current: None,
            exhausted,
        }
    }

    fn fill(&mut self, out: &mut Vec<u8>, limit: usize) -> usize {
        let mut added = 0usize;
        while added < limit {
            if self.current.is_none() {
                let Some(path) = self.buckets.get(self.next_bucket) else {
                    self.exhausted = true;
                    break;
                };
                self.next_bucket += 1;
                self.current = fs::read_dir(path).ok();
                if self.current.is_none() {
                    continue;
                }
            }
            let mut bucket_done = false;
            while added < limit {
                let Some(entry) = self.current.as_mut().and_then(|rd| rd.next()) else {
                    bucket_done = true;
                    break;
                };
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_chunk_filename(name) {
                    if let Some(bytes) = arcanet_ledger::decode_chunk_id_bytes(name) {
                        out.extend_from_slice(&bytes);
                        added += 1;
                    }
                }
            }
            if bucket_done {
                self.current = None;
            }
        }
        if added < limit {
            self.exhausted = true;
        }
        added
    }
}

struct InventoryUpload {
    sync_id: u64,
    next_seq: u64,
    feed: VaultInventoryFeed,
    in_flight: Option<OutboundRequestId>,
    awaiting_final: bool,
    sent_chunks: u64,
    sent_batches: u64,
    started: Instant,
    /// Vault (chunk_count, usage_bytes) snapshot when this scan started.
    vault_stats: (usize, u64),
}

impl InventoryUpload {
    fn new(vault: &Vault, vault_stats: (usize, u64)) -> Self {
        let sync_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            | 1;
        Self {
            sync_id,
            next_seq: 0,
            feed: VaultInventoryFeed::new(vault),
            in_flight: None,
            awaiting_final: false,
            sent_chunks: 0,
            sent_batches: 0,
            started: Instant::now(),
            vault_stats,
        }
    }

    fn build_batch(&mut self) -> (Vec<u8>, bool) {
        let mut data = Vec::with_capacity(INVENTORY_BATCH_CHUNKS * 32);
        let count = self.feed.fill(&mut data, INVENTORY_BATCH_CHUNKS);
        self.sent_chunks += count as u64;
        self.sent_batches += 1;
        let done = self.feed.exhausted || count < INVENTORY_BATCH_CHUNKS;
        (data, done)
    }
}

fn send_ledger_manifest_registrations(
    ledger: &mut LedgerBehaviour,
    relay: PeerId,
    manifest_dir: &Path,
    seen_files: &mut HashSet<String>,
    max_requests: usize,
) -> usize {
    if max_requests == 0 {
        return 0;
    }
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return 0;
    };
    let mut requests = 0usize;
    let mut batch: Vec<ledger_protocol::ManifestRegistration> = Vec::new();
    let mut chunk_total = 0usize;
    for entry in rd.flatten() {
        if requests >= max_requests {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(file_key) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if seen_files.contains(&file_key) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            seen_files.insert(file_key);
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&text) else {
            seen_files.insert(file_key);
            continue;
        };
        let mut seen = HashSet::new();
        let mut chunks = Vec::new();
        for stripe in &envelope.core.stripes {
            for chunk_id in stripe {
                if seen.insert(chunk_id.clone()) {
                    chunks.push(chunk_id.clone());
                }
                if chunks.len() >= 8192 {
                    break;
                }
            }
            if chunks.len() >= 8192 {
                break;
            }
        }
        if chunks.is_empty() || envelope.core.original_size == 0 {
            seen_files.insert(file_key);
            continue;
        }
        let chunks_len = chunks.len();
        if !batch.is_empty() && (batch.len() >= 32 || chunk_total + chunks_len > 2048) {
            let _ = ledger.send_request(
                &relay,
                LedgerRequest::RegisterManifests {
                    manifests: std::mem::take(&mut batch),
                },
            );
            requests += 1;
            chunk_total = 0;
            if requests >= max_requests {
                // Re-process this manifest on the next call.
                break;
            }
        }
        seen_files.insert(file_key);
        chunk_total += chunks_len;
        batch.push(ledger_protocol::ManifestRegistration {
            manifest_id: envelope.manifest_id,
            book_id: envelope.core.book_id,
            md5: envelope.metadata.md5.unwrap_or_default(),
            original_size: envelope.core.original_size,
            chunks,
        });
    }
    if requests < max_requests && !batch.is_empty() {
        let _ = ledger.send_request(
            &relay,
            LedgerRequest::RegisterManifests { manifests: batch },
        );
        requests += 1;
    }
    requests
}

/// Apply current config-derived parameters to a loaded ledger while keeping
/// the persisted network identity/genesis intact.
fn apply_runtime_ledger_params(
    engine: &mut arcanet_ledger::LedgerEngine,
    params: arcanet_ledger::ArcParams,
) {
    let network_id = engine.network_id.clone();
    engine.params = params;
    engine.params.network_id = network_id;
}

fn resolve_data_path(data_dir: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        data_dir.join(path)
    }
}

fn load_catalog_snapshot(path: &Path) -> Result<arcanet_ledger::CatalogSnapshot, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let md5s: Vec<String> = match serde_json::from_str::<Vec<String>>(&text) {
        Ok(values) => values,
        Err(_) => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(String::from)
            .collect(),
    };
    Ok(arcanet_ledger::CatalogSnapshot::from_md5s(1, md5s))
}

fn load_manifest_registry(
    path: &Path,
) -> Result<BTreeMap<String, arcanet_ledger::LegalManifest>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn peer_public_key(peer: &PeerId) -> Option<libp2p::identity::PublicKey> {
    let bytes = peer.to_bytes();
    if bytes.len() < 2 || bytes[0] != 0 {
        return None;
    }
    let len = bytes[1] as usize;
    if len == 0 || len != bytes.len().saturating_sub(2) {
        return None;
    }
    libp2p::identity::PublicKey::try_decode_protobuf(&bytes[2..]).ok()
}

fn verify_buyer_ack_signature(ack: &arcanet_ledger::BuyerChunkAck) -> Result<(), String> {
    let buyer_peer = ack
        .buyer
        .parse::<PeerId>()
        .map_err(|_| "invalid buyer peer id".to_string())?;
    let public_key = peer_public_key(&buyer_peer).ok_or("buyer public key unavailable")?;
    let payload = ledger_protocol::buyer_ack_payload(
        &ack.download_id,
        &ack.buyer,
        &ack.chunk_id,
        &ack.provider_id,
        ack.bytes,
    );
    if !public_key.verify(&payload, &ack.buyer_signature) {
        return Err("invalid BuyerChunkAck buyer signature".into());
    }
    Ok(())
}

struct PendingStorageChallenge {
    peer: String,
    chunk_id: String,
    created: Instant,
}

fn whitelisted_chunks_for(
    peer: &str,
    entries: &[arcanet_ledger::InventoryEntry],
    registry: &arcanet_ledger::StorageRegistry,
) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        let Some(manifest) = registry.manifest(&entry.manifest_id) else {
            continue;
        };
        if manifest.chunk_bytes_for(&entry.chunk_id, peer).is_none() {
            continue;
        }
        if !out.contains(&entry.chunk_id) {
            out.push(entry.chunk_id.clone());
        }
    }
    out
}

fn handle_ledger_request(
    peer: PeerId,
    request: LedgerRequest,
    engine: &mut arcanet_ledger::LedgerEngine,
    challenges: &mut HashMap<String, PendingStorageChallenge>,
    ledger_path: &Path,
) -> LedgerResponse {
    let peer_id = peer.to_string();
    let slot = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 300)
        .unwrap_or(0);
    let save =
        |engine: &arcanet_ledger::LedgerEngine| -> Result<(), String> { engine.save(ledger_path) };
    match request {
        LedgerRequest::Register => {
            if !engine.accounts.contains_key(&peer_id) {
                engine.register_account(&peer_id, false, slot);
                if let Err(e) = save(engine) {
                    return LedgerResponse::Error { message: e };
                }
            }
            LedgerResponse::Ok {
                message: "registered".into(),
            }
        }
        LedgerRequest::Heartbeat => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            engine.heartbeat(&peer_id, slot);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: "heartbeat".into(),
            }
        }
        LedgerRequest::Faucet => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let amount = engine.params.faucet_units;
            match engine.faucet(&peer_id, amount) {
                Ok(()) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: format!("faucet {amount} units"),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::QueryAccount => {
            let account = engine.accounts.get(&peer_id);
            LedgerResponse::Account {
                registered: account.is_some(),
                is_relay: account.map(|a| a.is_relay).unwrap_or(false),
                balance_units: engine.ledger.balance(&peer_id),
                online_minutes: engine.online_minutes_in_window(&peer_id, slot),
                checkpoint_hash: engine.checkpoint_hash(),
                faucet_claimed: engine.faucet_claimed.contains(&peer_id),
            }
        }
        LedgerRequest::QueryAccountOf { peer: target } => {
            let target = target.trim().to_string();
            if target.is_empty() || target.parse::<PeerId>().is_err() {
                return LedgerResponse::Error {
                    message: "invalid target peer id".into(),
                };
            }
            let account = engine.accounts.get(&target);
            LedgerResponse::Account {
                registered: account.is_some(),
                is_relay: account.map(|a| a.is_relay).unwrap_or(false),
                balance_units: engine.ledger.balance(&target),
                online_minutes: engine.online_minutes_in_window(&target, slot),
                checkpoint_hash: engine.checkpoint_hash(),
                faucet_claimed: engine.faucet_claimed.contains(&target),
            }
        }
        LedgerRequest::QueryCheckpoint => LedgerResponse::Checkpoint {
            network_id: engine.network_id.clone(),
            genesis_hash: engine.genesis_hash.clone(),
            seq: engine.event_count(),
            hash: engine.checkpoint_hash(),
            relay: String::new(),
            relay_signature: Vec::new(),
        },
        LedgerRequest::QueryHistory { peer, limit } => {
            let target = peer
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| peer_id.clone());
            if target.parse::<PeerId>().is_err() {
                return LedgerResponse::Error {
                    message: "invalid target peer id".into(),
                };
            }
            let limit = if limit == 0 {
                100
            } else {
                limit.min(1000) as usize
            };
            LedgerResponse::History {
                entries: engine.account_history(&target, limit),
                peer: target,
            }
        }
        LedgerRequest::RegisterManifests { manifests } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if manifests.len() > 128 {
                return LedgerResponse::Error {
                    message: "too many manifests in one batch".into(),
                };
            }
            let mut registered = 0usize;
            let mut skipped = 0usize;
            for reg in manifests {
                if reg.manifest_id.trim().is_empty()
                    || reg.manifest_id.len() > 128
                    || reg.book_id.trim().is_empty()
                    || reg.book_id.len() > 128
                    || reg.original_size == 0
                    || reg.chunks.is_empty()
                    || reg.chunks.len() > 8192
                {
                    skipped += 1;
                    continue;
                }
                let md5 = reg.md5.trim().to_ascii_lowercase();
                let known_book = engine.rewarded_books.contains(&reg.book_id)
                    || engine.demand.contains_key(&reg.book_id);
                let catalog_ok = match &engine.catalog {
                    Some(catalog) if !catalog.is_empty() => {
                        (!md5.is_empty() && catalog.contains_md5(&md5)) || known_book
                    }
                    _ => true,
                };
                if !catalog_ok {
                    skipped += 1;
                    continue;
                }
                let shard_len = arcanet_core::canonical_shard_size(reg.original_size) as u64;
                let mut chunks = BTreeMap::new();
                let mut all_valid = true;
                for chunk_id in &reg.chunks {
                    if !arcanet_core::is_valid_chunk_id(chunk_id) {
                        all_valid = false;
                        break;
                    }
                    chunks.insert(chunk_id.clone(), shard_len);
                }
                if !all_valid || chunks.is_empty() {
                    skipped += 1;
                    continue;
                }
                let already_registered = engine
                    .storage_registry
                    .manifest(&reg.manifest_id)
                    .is_some_and(|existing| {
                        existing.chunks.len() == chunks.len()
                            && chunks
                                .iter()
                                .all(|(k, v)| existing.chunks.get(k) == Some(v))
                    });
                if already_registered {
                    continue;
                }
                engine.register_manifest(
                    &reg.manifest_id,
                    arcanet_ledger::LegalManifest {
                        chunks,
                        allowed_holders: BTreeMap::new(),
                    },
                );
                registered += 1;
            }
            if registered > 0 {
                if let Err(e) = save(engine) {
                    return LedgerResponse::Error { message: e };
                }
                info!(
                    "[Ledger] 自动登记合法 Manifest {} 个（跳过 {} 个）",
                    registered, skipped
                );
            }
            LedgerResponse::Ok {
                message: format!("manifests registered={registered} skipped={skipped}"),
            }
        }
        LedgerRequest::SubmitInventory { entries } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if entries.len() > 4096 {
                return LedgerResponse::Error {
                    message: "inventory too large".into(),
                };
            }
            let weight =
                arcanet_ledger::verify_storage_weight(&peer_id, &entries, &engine.storage_registry);
            let legal_chunks = whitelisted_chunks_for(&peer_id, &entries, &engine.storage_registry);
            if weight == 0 || legal_chunks.is_empty() {
                return LedgerResponse::Error {
                    message: "no whitelisted chunks in inventory".into(),
                };
            }
            engine.submit_inventory(&peer_id, entries);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % legal_chunks.len();
            let chunk_id = legal_chunks[idx].clone();
            let challenge_id = blake3::hash(format!("{peer_id}|{chunk_id}|{nonce}").as_bytes())
                .to_hex()
                .to_string();
            challenges.insert(
                challenge_id.clone(),
                PendingStorageChallenge {
                    peer: peer_id,
                    chunk_id: chunk_id.clone(),
                    created: Instant::now(),
                },
            );
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                nonce,
                proof_mode: "chunk".into(),
            }
        }
        LedgerRequest::InventoryBatch {
            sync_id,
            seq,
            data,
            done,
        } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let ack = match engine.submit_inventory_batch(&peer_id, sync_id, seq, &data, done) {
                Ok(ack) => ack,
                Err(e) => {
                    return LedgerResponse::Error { message: e };
                }
            };
            if !done {
                return LedgerResponse::Ok {
                    message: format!("inventory batch accepted: legal_chunks={}", ack.legal_chunks),
                };
            }
            let count = engine.compact_inventory_chunk_count(&peer_id);
            if count == 0 || ack.weight_bytes == 0 {
                info!(
                    "[Ledger] 分片库存同步完成 peer={} legal_chunks=0 weight_bytes=0",
                    short_id(&peer_id)
                );
                return LedgerResponse::Ok {
                    message: "inventory synced: chunks=0 weight=0".into(),
                };
            }
            info!(
                "[Ledger] 分片库存同步完成 peer={} legal_chunks={} weight_bytes={}",
                short_id(&peer_id),
                count,
                ack.weight_bytes
            );
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % count;
            let Some(chunk_bytes) = engine.compact_inventory_chunk_at(&peer_id, idx) else {
                return LedgerResponse::Error {
                    message: "inventory empty after verification".into(),
                };
            };
            let chunk_id = arcanet_ledger::encode_chunk_id_hex(&chunk_bytes);
            let challenge_id = blake3::hash(format!("{peer_id}|{chunk_id}|{nonce}").as_bytes())
                .to_hex()
                .to_string();
            challenges.insert(
                challenge_id.clone(),
                PendingStorageChallenge {
                    peer: peer_id,
                    chunk_id: chunk_id.clone(),
                    created: Instant::now(),
                },
            );
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                nonce,
                proof_mode: "chunk".into(),
            }
        }
        LedgerRequest::RequestStorageChallenge => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let count = engine.peer_storage_chunk_count(&peer_id);
            if count == 0 {
                return LedgerResponse::Ok {
                    message: "no storage inventory to challenge".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % count;
            let Some(chunk_id) = engine.peer_storage_chunk_id(&peer_id, idx) else {
                return LedgerResponse::Error {
                    message: "inventory chunk lookup failed".into(),
                };
            };
            let challenge_id = blake3::hash(format!("{peer_id}|{chunk_id}|{nonce}").as_bytes())
                .to_hex()
                .to_string();
            challenges.insert(
                challenge_id.clone(),
                PendingStorageChallenge {
                    peer: peer_id,
                    chunk_id: chunk_id.clone(),
                    created: Instant::now(),
                },
            );
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                nonce,
                proof_mode: "chunk".into(),
            }
        }
        LedgerRequest::SubmitStorageProof {
            challenge_id,
            chunk_id,
            data,
            proof_mode,
            subchunk_merkle: _,
        } => {
            let Some(pending) = challenges.remove(&challenge_id) else {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} reason=unknown or expired challenge",
                    peer_id
                );
                return LedgerResponse::Error {
                    message: "unknown or expired challenge".into(),
                };
            };
            if pending.peer != peer_id || pending.chunk_id != chunk_id {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} reason=challenge mismatch",
                    peer_id
                );
                return LedgerResponse::Error {
                    message: "challenge mismatch".into(),
                };
            }
            let valid = proof_mode == "chunk"
                && data.len() <= 256 * 1024
                && blake3::hash(&data).to_hex().as_str() == chunk_id;
            let current_hour = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() / 3600)
                .unwrap_or(0);
            if !valid {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} chunk={} proof_mode={} bytes={} reason=invalid proof",
                    peer_id,
                    chunk_id,
                    proof_mode,
                    data.len()
                );
                engine.record_storage_challenge(&peer_id, 0, false);
                let _ = save(engine);
                return LedgerResponse::Error {
                    message: "storage proof failed".into(),
                };
            }
            // `storage_valid_until_hour` is an exclusive hour bound. The +1
            // makes a configured N-hour interval cover at least N full hours
            // instead of expiring at the next top-of-hour boundary.
            let valid_until =
                current_hour + engine.params.storage_challenge_interval_hours + 1;
            engine.record_storage_challenge(&peer_id, valid_until, true);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            let weight = engine.peer_storage_weight(&peer_id);
            info!(
                "[Ledger] 存储挑战通过 peer={} weight_bytes={} valid_until_hour={}",
                peer_id, weight, valid_until
            );
            LedgerResponse::StorageAccepted {
                weight_bytes: weight,
                valid_until_hour: valid_until,
            }
        }
        LedgerRequest::OpenDownload {
            book_size,
            download_id,
            book_id,
        } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if download_id.is_empty() || download_id.len() > 64 {
                return LedgerResponse::Error {
                    message: "invalid download_id".into(),
                };
            }
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            match engine.open_download(
                &download_id,
                &peer_id,
                book_size,
                book_id.as_deref(),
                now_unix,
            ) {
                Ok(escrow) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::DownloadOpened {
                        download_id,
                        price_units: escrow.price_units,
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::SubmitBuyerAck(ack) => {
            if ack.provider_id != peer_id && ack.buyer != peer_id {
                return LedgerResponse::Error {
                    message: "buyer or provider must submit BuyerChunkAck".into(),
                };
            }
            if let Err(message) = verify_buyer_ack_signature(&ack) {
                return LedgerResponse::Error { message };
            }
            match engine.submit_buyer_ack(ack) {
                Ok(()) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: "ack accepted".into(),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::SettleDownload { download_id, acks } => {
            let Some(state) = engine.downloads.get(&download_id) else {
                return LedgerResponse::Error {
                    message: "download not found".into(),
                };
            };
            if state.escrow.buyer != peer_id {
                return LedgerResponse::Error {
                    message: "only buyer can settle this download".into(),
                };
            }
            let book_id = state.escrow.book_id.clone();
            if acks.len() > 4096 {
                return LedgerResponse::Error {
                    message: "too many acks".into(),
                };
            }
            for ack in acks {
                if let Err(message) = verify_buyer_ack_signature(&ack) {
                    return LedgerResponse::Error { message };
                }
                if let Err(e) = engine.submit_buyer_ack(ack) {
                    return LedgerResponse::Error { message: e };
                }
            }
            let slot = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() / 300)
                .unwrap_or(0);
            let eligible = engine.online_eligible(slot);
            let online_peers: Vec<String> = eligible
                .iter()
                .filter(|p| {
                    !engine
                        .accounts
                        .get(*p)
                        .is_some_and(|account| account.is_relay)
                })
                .cloned()
                .collect();
            let online_relays: Vec<String> = eligible
                .iter()
                .filter(|p| {
                    engine
                        .accounts
                        .get(*p)
                        .is_some_and(|account| account.is_relay)
                })
                .cloned()
                .collect();
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            match engine.settle_download(&download_id, &online_peers, &online_relays, seed) {
                Ok(outcome) => {
                    if let Some(book_id) = book_id {
                        let unix = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1);
                        let batch_id = format!(
                            "unlock-{}",
                            &blake3::hash(format!("{peer_id}|{book_id}|{unix}").as_bytes())
                                .to_hex()
                                .to_string()[..24]
                        );
                        let start_online = engine
                            .demand
                            .get(&book_id)
                            .map(|tracker| engine.online_minutes_total(&tracker.importer))
                            .unwrap_or(0);
                        let associated = engine.demand.get(&book_id).is_some_and(|tracker| {
                            engine.are_transfer_linked(&peer_id, &tracker.importer)
                        });
                        if let Err(e) = engine.record_demand_download(
                            &book_id,
                            &peer_id,
                            associated,
                            &batch_id,
                            start_online,
                        ) {
                            warn!("[Ledger] 记录需求下载失败 book={book_id}: {e}");
                        }
                    }
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Settlement(outcome)
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::TimeoutDownload { download_id } => {
            match engine.timeout_download(&download_id) {
                Ok(outcome) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Settlement(outcome)
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::Transfer { to, amount_units } => {
            let Ok(recipient) = to.parse::<PeerId>() else {
                return LedgerResponse::Error {
                    message: "invalid recipient peer id".into(),
                };
            };
            let to_id = recipient.to_string();
            match engine.transfer(&peer_id, &to_id, amount_units, slot) {
                Ok(receipt) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Transferred {
                        from: receipt.from,
                        to: receipt.to,
                        amount_units: receipt.amount_units,
                        net_units: receipt.net_units,
                        tax_burned_units: receipt.tax_burned_units,
                        balance_units: engine.ledger.balance(&peer_id),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::ResetTestnet => {
            let is_relay = engine
                .accounts
                .get(&peer_id)
                .is_some_and(|account| account.is_relay);
            if !is_relay {
                return LedgerResponse::Error {
                    message: "only relay may reset the testnet ledger".into(),
                };
            }
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            match engine.reset(seed) {
                Ok(mut fresh) => {
                    fresh.register_account(&peer_id, true, slot);
                    let genesis = fresh.genesis_hash.clone();
                    *engine = fresh;
                    challenges.clear();
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: format!("testnet ledger reset; genesis={genesis}"),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::ClaimCatalogImport { books } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if books.len() > 20_000 {
                return LedgerResponse::Error {
                    message: "import batch too large".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let batch_id = format!(
                "import-{}",
                &blake3::hash(format!("{peer_id}|{}|{nonce}", books.len()).as_bytes())
                    .to_hex()
                    .to_string()[..24]
            );
            let start_online = engine.online_minutes_total(&peer_id);
            match engine.claim_catalog_import(&batch_id, &peer_id, &books, start_online) {
                Ok(Some(grant)) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::ImportGrant {
                        granted: true,
                        batch_id: Some(batch_id),
                        book_count: grant.batch.book_count,
                        immediate_units: grant.immediate_units,
                        remaining_units: grant.batch.remaining_units,
                    }
                }
                Ok(None) => LedgerResponse::ImportGrant {
                    granted: false,
                    batch_id: None,
                    book_count: 0,
                    immediate_units: 0,
                    remaining_units: 0,
                },
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::RegisterNonCatalogBook { book_id } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            engine.register_non_catalog_candidate(&book_id, &peer_id);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: "candidate registered".into(),
            }
        }
        LedgerRequest::RegisterNonCatalogBooks { book_ids } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if book_ids.len() > 20_000 {
                return LedgerResponse::Error {
                    message: "candidate batch too large".into(),
                };
            }
            for book_id in &book_ids {
                engine.register_non_catalog_candidate(book_id, &peer_id);
            }
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: format!("candidates registered: {}", book_ids.len()),
            }
        }
        LedgerRequest::DemandDownload { book_id } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let batch_id = format!(
                "unlock-{}",
                &blake3::hash(format!("{peer_id}|{book_id}|{nonce}").as_bytes())
                    .to_hex()
                    .to_string()[..24]
            );
            let start_online = engine
                .demand
                .get(&book_id)
                .map(|tracker| engine.online_minutes_total(&tracker.importer))
                .unwrap_or(0);
            let associated = engine
                .demand
                .get(&book_id)
                .is_some_and(|tracker| engine.are_transfer_linked(&peer_id, &tracker.importer));
            match engine.record_demand_download(
                &book_id,
                &peer_id,
                associated,
                &batch_id,
                start_online,
            ) {
                Ok(Some(grant)) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::ImportGrant {
                        granted: true,
                        batch_id: Some(batch_id),
                        book_count: grant.batch.book_count,
                        immediate_units: grant.immediate_units,
                        remaining_units: grant.batch.remaining_units,
                    }
                }
                Ok(None) => LedgerResponse::ImportGrant {
                    granted: false,
                    batch_id: None,
                    book_count: 0,
                    immediate_units: 0,
                    remaining_units: 0,
                },
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
    }
}

/// Relay-only peer bookkeeping: relays never store book data. Their disk is used
/// solely for `identity.key` and this bounded list of peer IDs seen on the relay.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SeenPeerRecord {
    last_seen_unix: u64,
    agent_version: String,
    listen_addrs: Vec<String>,
}

type SeenPeerMap = BTreeMap<String, SeenPeerRecord>;

fn load_seen_peers(path: &Path) -> SeenPeerMap {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_seen_peers(path: &Path, map: &SeenPeerMap) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(map) {
        let _ = fs::write(path, bytes);
    }
}

fn mark_seen_peer(
    map: &mut SeenPeerMap,
    peer_id: PeerId,
    agent_version: Option<&str>,
    listen_addrs: &[Multiaddr],
) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let entry = map.entry(peer_id.to_string()).or_default();
    entry.last_seen_unix = now;
    if let Some(agent) = agent_version.filter(|a| !a.is_empty()) {
        entry.agent_version = agent.to_string();
    }
    if !listen_addrs.is_empty() {
        entry.listen_addrs = listen_addrs.iter().map(ToString::to_string).collect();
    }
    // Bound disk usage on small VPS disks: keep the most recently seen peers.
    while map.len() > 4096 {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, v)| v.last_seen_unix)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
}

fn handle_relay_chunk_request(
    peer: PeerId,
    request: ChunkProtocolRequest,
) -> ChunkProtocolResponse {
    match request {
        ChunkProtocolRequest::Get(req) => ChunkProtocolResponse::NotFound {
            chunk_id: req.chunk_id,
        },
        ChunkProtocolRequest::Put { chunk_id, .. } => {
            warn!(
                "[Relay] 拒绝存储分片 {}（中继节点不存储书籍数据，请求方 {}）",
                short_id(&chunk_id),
                peer
            );
            ChunkProtocolResponse::Error {
                message: "relay nodes do not store book chunks; use peer storage nodes".into(),
            }
        }
        ChunkProtocolRequest::GetManifest { lookup_key, .. } => {
            ChunkProtocolResponse::ManifestNotFound { lookup_key }
        }
        ChunkProtocolRequest::PutManifest { lookup_key, .. } => {
            warn!(
                "[Relay] 拒绝存储 Manifest {}（中继节点不存储书籍数据，请求方 {}）",
                short_id(&lookup_key),
                peer
            );
            ChunkProtocolResponse::Error {
                message: "relay nodes do not store manifests; use peer storage nodes".into(),
            }
        }
    }
}

fn relay_agent_version() -> String {
    format!("arcanet-relay/{}", env!("CARGO_PKG_VERSION"))
}

fn peer_agent_version() -> String {
    format!("arcanet-peer/{}", env!("CARGO_PKG_VERSION"))
}

fn multiaddr_is_unspecified(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| match p {
        Protocol::Ip4(ip) => ip.is_unspecified(),
        Protocol::Ip6(ip) => ip.is_unspecified(),
        _ => false,
    })
}

fn multiaddr_is_loopback(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| match p {
        Protocol::Ip4(ip) => ip.is_loopback(),
        Protocol::Ip6(ip) => ip.is_loopback(),
        _ => false,
    })
}

fn multiaddr_is_private_or_loopback(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| match p {
        Protocol::Ip4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Protocol::Ip6(ip) => {
            let segs = ip.segments();
            ip.is_loopback()
                || ip.is_unspecified()
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
        }
        _ => false,
    })
}

/// Do not advertise loopback/LAN addresses to WAN peers; allow LAN addresses
/// only when the peer itself was reached through a local address (e.g. LAN
/// tests). Loopback listen addresses are only accepted from a loopback peer,
/// otherwise a LAN peer's `127.0.0.1:port` would be learned and dialed as self.
fn allow_listen_addr(remote: Option<&Multiaddr>, listen_addr: &Multiaddr) -> bool {
    if multiaddr_is_unspecified(listen_addr) {
        return false;
    }
    if multiaddr_is_loopback(listen_addr) {
        return remote.is_some_and(multiaddr_is_loopback);
    }
    if multiaddr_is_private_or_loopback(listen_addr) {
        return remote
            .map(multiaddr_is_private_or_loopback)
            .unwrap_or(false);
    }
    true
}

/// A multiaddr containing both a network address and a transport we can dial.
fn multiaddr_is_dialable(addr: &Multiaddr) -> bool {
    let mut has_net = false;
    let mut has_transport = false;
    for p in addr.iter() {
        match p {
            Protocol::Ip4(_)
            | Protocol::Ip6(_)
            | Protocol::Dns4(_)
            | Protocol::Dns6(_)
            | Protocol::Dns(_) => has_net = true,
            Protocol::Tcp(_) | Protocol::Udp(_) => has_transport = true,
            _ => {}
        }
    }
    has_net && has_transport
}

/// 2. 家庭宽带 PC 节点行为（支持中继回落 + DCUtR 打洞）
#[derive(NetworkBehaviour)]
pub struct PeerBehaviour {
    pub relay_client: relay::client::Behaviour,
    pub dcutr: dcutr::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub kademlia: kad::Behaviour<kad::store::MemoryStore>,
    pub autonat: autonat::Behaviour,
    pub chunk: ChunkBehaviour,
    pub ledger: LedgerBehaviour,
}

struct PendingPut {
    peer: PeerId,
    attempts: u32,
    in_flight: bool,
}

struct UploadSending {
    opts: UploadOptions,
    manifest: CoreManifest,
    metadata: BookMetadata,
    chunks: Vec<Chunk>,
    pending: HashMap<usize, PendingPut>,
    in_flight: HashMap<OutboundRequestId, usize>,
    total: usize,
    manifest_targets: Vec<PeerId>,
    manifest_blob: Option<(String, Vec<u8>)>,
    manifest_pending: HashMap<PeerId, PendingPut>,
    manifest_in_flight: HashMap<OutboundRequestId, PeerId>,
    /// Remaining files of a batch upload, processed sequentially.
    remaining: Vec<UploadOptions>,
    /// Completed file results for this upload/batch task.
    results: Vec<UploadOutcome>,
}

#[derive(Debug, Clone)]
struct UploadOutcome {
    file: PathBuf,
    ok: bool,
    detail: String,
}

impl UploadOutcome {
    fn success(file: &Path, detail: impl Into<String>) -> Self {
        Self {
            file: file.to_path_buf(),
            ok: true,
            detail: detail.into(),
        }
    }

    fn failure(file: &Path, detail: impl Into<String>) -> Self {
        Self {
            file: file.to_path_buf(),
            ok: false,
            detail: detail.into(),
        }
    }
}

fn upload_failure_from_state(state: &PeerTaskState, error: &anyhow::Error) -> Option<String> {
    match state {
        PeerTaskState::UploadWait { opts, results, .. } => {
            let mut results = results.clone();
            results.push(UploadOutcome::failure(&opts.file, format!("{error:#}")));
            Some(upload_outcome_summary(&results, opts.local_only))
        }
        PeerTaskState::Uploading(up) => {
            let mut results = up.results.clone();
            results.push(UploadOutcome::failure(&up.opts.file, format!("{error:#}")));
            Some(upload_outcome_summary(&results, up.opts.local_only))
        }
        _ => None,
    }
}

fn upload_outcome_summary(results: &[UploadOutcome], local_only: bool) -> String {
    let action = if local_only { "本地导入" } else { "上传" };
    if results.len() == 1 {
        let r = &results[0];
        return if r.ok {
            format!(
                "{action}成功：{}（{}）",
                r.file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown"),
                r.detail
            )
        } else {
            format!(
                "{action}失败：{}：{}",
                r.file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown"),
                r.detail
            )
        };
    }
    let ok_count = results.iter().filter(|r| r.ok).count();
    let fail_count = results.len() - ok_count;
    let mut parts = vec![format!("{action}完成：成功 {ok_count}，失败 {fail_count}")];
    let mut ok_names: Vec<&str> = results
        .iter()
        .filter(|r| r.ok)
        .filter_map(|r| r.file.file_name().and_then(|n| n.to_str()))
        .collect();
    let mut fail_items: Vec<String> = results
        .iter()
        .filter(|r| !r.ok)
        .map(|r| {
            format!(
                "{}（{}）",
                r.file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown"),
                r.detail
            )
        })
        .collect();
    if !ok_names.is_empty() {
        if ok_names.len() > 3 {
            ok_names.truncate(3);
            parts.push(format!("成功：{} 等", ok_names.join("、")));
        } else {
            parts.push(format!("成功：{}", ok_names.join("、")));
        }
    }
    if !fail_items.is_empty() {
        if fail_items.len() > 3 {
            fail_items.truncate(3);
            parts.push(format!("失败：{} 等", fail_items.join("；")));
        } else {
            parts.push(format!("失败：{}", fail_items.join("；")));
        }
    }
    parts.join("；")
}

struct RebalanceJob {
    chunk_id: String,
    target: PeerId,
    attempts: u32,
    in_flight: bool,
    done: bool,
    failed: bool,
    size: u64,
}

struct RebalanceManifestJob {
    lookup_key: String,
    target: PeerId,
    attempts: u32,
    in_flight: bool,
    done: bool,
    failed: bool,
}

struct RebalanceRun {
    opts: RebalanceOptions,
    initialized: bool,
    jobs: Vec<RebalanceJob>,
    in_flight: HashMap<OutboundRequestId, usize>,
    manifest_jobs: Vec<RebalanceManifestJob>,
    manifest_blobs: HashMap<String, Vec<u8>>,
    manifest_in_flight: HashMap<OutboundRequestId, usize>,
    /// Chunk ids that placement assigns to this node for at least one book;
    /// they must not be deleted even if another book assigns them remotely.
    keep_local: HashSet<String>,
    pushed: usize,
    failed: usize,
    freed_bytes: u64,
    wait_logged: Option<usize>,
    wait_since: Option<Instant>,
}

struct ProbeRun {
    started: Instant,
    wait: Duration,
}

struct ManifestResolveRun {
    opts: DownloadByMd5Options,
    lookup_key: String,
    started: Instant,
    last_provider_query: Option<Instant>,
    provider_queries: HashSet<kad::QueryId>,
    providers: HashSet<PeerId>,
    last_requested: HashMap<PeerId, Instant>,
    in_flight: HashMap<OutboundRequestId, PeerId>,
    bad_peers: HashSet<PeerId>,
    resolved: Option<(ManifestEnvelope, Vec<u8>)>,
    wait_logged: bool,
}

struct PendingFetch {
    attempts: u32,
    in_flight: bool,
    tried: HashSet<PeerId>,
}

struct DownloadRun {
    opts: DownloadOptions,
    manifest_id: String,
    manifest: CoreManifest,
    metadata: BookMetadata,
    collected: HashMap<String, Vec<u8>>,
    pending: HashMap<String, PendingFetch>,
    in_flight: HashMap<OutboundRequestId, String>,
    total: usize,
    initialized: bool,
    last_progress: Instant,
    provider_queries: HashMap<kad::QueryId, String>,
    provider_tried_queries: HashSet<String>,
    known_providers: HashMap<String, Vec<PeerId>>,
    /// Set for downloads resolved from `md5:`; the restored file must match it.
    expected_md5: Option<String>,
    ledger_download_id: Option<String>,
    ledger_relay: Option<PeerId>,
    pending_buyer_acks: Vec<(String, String, u64)>,
    ledger_acks: Vec<arcanet_ledger::BuyerChunkAck>,
    ledger_open_request: Option<OutboundRequestId>,
    ledger_open_sent_at: Option<Instant>,
    ledger_open_confirmed: bool,
    ledger_failure: Option<String>,
    ledger_settled: bool,
}

impl DownloadRun {
    /// Chunk ids still needed so that every stripe has at least K collected shards.
    fn needed_ids(&self) -> HashSet<String> {
        let k = self.manifest.erasure.data_shards as usize;
        let mut needed = HashSet::new();
        for stripe in &self.manifest.stripes {
            let mut present = 0usize;
            let mut seen = HashSet::new();
            let mut missing = Vec::new();
            for id in stripe {
                if !seen.insert(id.as_str()) {
                    continue;
                }
                if self.collected.contains_key(id) {
                    present += 1;
                } else {
                    missing.push(id.clone());
                }
            }
            if present < k {
                needed.extend(missing);
            }
        }
        needed
    }
}

fn download_run_from_envelope(
    output: PathBuf,
    envelope: ManifestEnvelope,
    expected_md5: Option<String>,
) -> Result<DownloadRun> {
    let ManifestEnvelope {
        manifest_id,
        core: manifest,
        metadata,
    } = envelope;
    let mut pending = HashMap::new();
    let mut seen = HashSet::new();
    for stripe in &manifest.stripes {
        for id in stripe {
            if seen.insert(id.clone()) {
                pending.insert(
                    id.clone(),
                    PendingFetch {
                        attempts: 0,
                        in_flight: false,
                        tried: HashSet::new(),
                    },
                );
            }
        }
    }
    let total = pending.len();
    Ok(DownloadRun {
        opts: DownloadOptions {
            manifest: PathBuf::new(),
            output,
        },
        manifest_id,
        manifest,
        metadata,
        collected: HashMap::new(),
        pending,
        in_flight: HashMap::new(),
        total,
        initialized: false,
        last_progress: Instant::now(),
        provider_queries: HashMap::new(),
        provider_tried_queries: HashSet::new(),
        known_providers: HashMap::new(),
        expected_md5,
        ledger_download_id: None,
        ledger_relay: None,
        pending_buyer_acks: Vec::new(),
        ledger_acks: Vec::new(),
        ledger_open_request: None,
        ledger_open_sent_at: None,
        ledger_open_confirmed: false,
        ledger_failure: None,
        ledger_settled: false,
    })
}

/// Find a local manifest by normalized MD5 metadata.
fn find_local_manifest_by_md5(manifest_dir: &Path, md5: &str) -> Option<ManifestEnvelope> {
    let rd = fs::read_dir(manifest_dir).ok()?;
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(json) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&json) else {
            continue;
        };
        if let Some(meta_md5) = envelope.metadata.md5.as_deref() {
            if normalize_md5(meta_md5).ok().as_deref() == Some(md5) {
                return Some(envelope);
            }
        }
    }
    None
}

fn write_manifest_file(manifest_dir: &Path, envelope: &ManifestEnvelope) -> Result<()> {
    fs::create_dir_all(manifest_dir)
        .with_context(|| format!("创建 manifest 目录失败: {}", manifest_dir.display()))?;
    let path = manifest_dir.join(format!("{}.json", envelope.core.book_id));
    let json = envelope.to_json()?;
    fs::write(&path, json).with_context(|| format!("写入 manifest 失败: {}", path.display()))?;
    Ok(())
}

const KNOWN_DOWNLOAD_EXTENSIONS: &[&str] = &[
    "pdf", "djvu", "epub", "mobi", "azw3", "azw", "txt", "zip", "rar", "7z", "cbz", "cbr", "cfb",
    "doc", "docx", "rtf", "html", "htm", "xml", "jpg", "jpeg", "png", "gif", "bin",
];

fn plausible_extension(ext: &str) -> Option<String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

fn source_download_extension(metadata: &BookMetadata) -> Option<String> {
    if let Some(format) = &metadata.format {
        if let Some(ext) = plausible_extension(format) {
            if ext != "bin" {
                return Some(ext);
            }
        }
    }
    if let Some(name) = &metadata.original_filename {
        if let Some(ext) = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(plausible_extension)
        {
            if ext != "bin" {
                return Some(ext);
            }
        }
    }
    for source in &metadata.sources {
        if let Some(filepath) = &source.filepath {
            if let Some(ext) = Path::new(filepath)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_extension)
            {
                return Some(ext);
            }
        }
    }
    if let Some(ext) = Path::new(metadata.title.trim())
        .extension()
        .and_then(|e| e.to_str())
        .and_then(plausible_extension)
    {
        if KNOWN_DOWNLOAD_EXTENSIONS.contains(&ext.as_str()) {
            return Some(ext);
        }
    }
    None
}

fn looks_like_text_bytes(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(4096)];
    if sample.is_empty() || sample.contains(&0) {
        return false;
    }
    match std::str::from_utf8(sample) {
        Ok(text) => text
            .chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')),
        Err(_) => false,
    }
}

fn sniff_binary_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"%PDF") {
        Some("pdf")
    } else if data.starts_with(b"AT&TFORM") {
        Some("djvu")
    } else if data.starts_with(b"PK\x03\x04") {
        let head = &data[..data.len().min(4096)];
        let needle = b"application/epub+zip";
        if head.windows(needle.len()).any(|w| w == needle) {
            Some("epub")
        } else {
            Some("zip")
        }
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if data.starts_with(b"GIF8") {
        Some("gif")
    } else if data.starts_with(&[0xd0, 0xcf, 0x11, 0xe0]) {
        Some("cfb")
    } else if data.starts_with(b"{\\rtf") {
        Some("rtf")
    } else if data.starts_with(b"<html") || data.starts_with(b"<!DOCTYPE") {
        Some("html")
    } else if data.starts_with(b"<?xml") {
        Some("xml")
    } else if data.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) {
        Some("7z")
    } else if data.starts_with(b"Rar!") {
        Some("rar")
    } else if data.starts_with(&[0x1f, 0x8b]) {
        Some("gz")
    } else if data.starts_with(b"BZh") {
        Some("bz2")
    } else if data.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        Some("xz")
    } else if looks_like_text_bytes(data) {
        Some("txt")
    } else {
        None
    }
}

fn infer_download_extension(data: &[u8], metadata: &BookMetadata) -> String {
    let source_ext = source_download_extension(metadata);
    if let Some(ext) = source_ext.as_deref() {
        if ext != "bin" {
            return ext.to_string();
        }
    }
    if let Some(ext) = sniff_binary_extension(data) {
        return ext.to_string();
    }
    source_ext.unwrap_or_else(|| "bin".to_string())
}

fn sanitize_download_stem(value: &str) -> String {
    let mut out = String::new();
    for (count, c) in value.trim().chars().enumerate() {
        if count >= 120 {
            break;
        }
        let mapped = if c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            c
        };
        out.push(mapped);
    }
    let trimmed = out
        .trim()
        .trim_matches(|c| c == '.' || c == ' ')
        .to_string();
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed
    }
}

fn generated_download_name(
    manifest: &CoreManifest,
    metadata: &BookMetadata,
    expected_md5: Option<&str>,
    ext: &str,
) -> String {
    if let Some(original) = metadata.original_filename.as_deref() {
        let sanitized = sanitize_download_stem(original);
        if sanitized != "download" {
            let existing_ext = Path::new(&sanitized)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_extension);
            return match existing_ext {
                Some(existing) if existing != "bin" => sanitized,
                _ => {
                    let mut path = PathBuf::from(&sanitized);
                    path.set_extension(ext);
                    path.to_string_lossy().into_owned()
                }
            };
        }
    }
    let title = metadata.title.trim();
    let mut stem = if title.is_empty() {
        if let Some(md5) = expected_md5.or(metadata.md5.as_deref()) {
            md5.to_string()
        } else {
            manifest.book_id.chars().take(16).collect()
        }
    } else {
        sanitize_download_stem(title)
    };
    let suffix = format!(".{ext}").to_ascii_lowercase();
    if !stem.to_ascii_lowercase().ends_with(&suffix) {
        stem.push('.');
        stem.push_str(ext);
    }
    stem
}

fn resolve_download_output(
    requested: &Path,
    plaintext: &[u8],
    manifest: &CoreManifest,
    metadata: &BookMetadata,
    expected_md5: Option<&str>,
) -> PathBuf {
    let ext = infer_download_extension(plaintext, metadata);
    let raw = requested.to_string_lossy();
    let is_dir = requested.is_dir() || raw.ends_with('/') || raw.ends_with('\\');
    if is_dir {
        let name = generated_download_name(manifest, metadata, expected_md5, &ext);
        return requested.join(name);
    }
    let mut out = requested.to_path_buf();
    match out.extension().and_then(|e| e.to_str()) {
        None => {
            out.set_extension(&ext);
        }
        Some(existing) if existing.eq_ignore_ascii_case("bin") && ext != "bin" => {
            out.set_extension(&ext);
        }
        _ => {}
    }
    out
}

enum PeerTaskState {
    UploadWait {
        opts: UploadOptions,
        started: Instant,
        remaining: Vec<UploadOptions>,
        results: Vec<UploadOutcome>,
    },
    Uploading(UploadSending),
    /// Resolve an encrypted manifest from `md5:` using connected peers/DHT.
    ResolvingManifest(ManifestResolveRun),
    Downloading(DownloadRun),
    Rebalancing(RebalanceRun),
    Importing {
        opts: ImportTaskOptions,
        status: Option<Arc<Mutex<DaemonStatus>>>,
    },
    Probing(ProbeRun),
}

enum TaskDrive {
    Continue,
    Finished(Option<String>),
}

fn handle_chunk_response(
    task_state: &mut Option<PeerTaskState>,
    request_id: OutboundRequestId,
    peer: PeerId,
    response: ChunkProtocolResponse,
) {
    let Some(state) = task_state.as_mut() else {
        warn!(
            "[Chunk] 收到未预期的响应 peer={} request_id={:?} {}",
            peer,
            request_id,
            response_summary(&response)
        );
        return;
    };
    match state {
        PeerTaskState::Uploading(up) => {
            if let Some(expected_peer) = up.manifest_in_flight.remove(&request_id) {
                match &response {
                    ChunkProtocolResponse::ManifestStored { lookup_key } => {
                        if let Some((expected_key, _)) = &up.manifest_blob {
                            if lookup_key == expected_key {
                                up.manifest_pending.remove(&expected_peer);
                                info!(
                                    "[Upload] 加密 Manifest {} 已复制到 {}",
                                    short_id(lookup_key),
                                    expected_peer
                                );
                            } else {
                                warn!(
                                    "[Upload] Manifest 响应 key 不匹配: 期望 {} 实际 {}",
                                    short_id(expected_key),
                                    short_id(lookup_key)
                                );
                                if let Some(p) = up.manifest_pending.get_mut(&expected_peer) {
                                    p.in_flight = false;
                                }
                            }
                        }
                    }
                    other => {
                        if let Some(p) = up.manifest_pending.get_mut(&expected_peer) {
                            p.in_flight = false;
                        }
                        warn!(
                            "[Upload] 推送 Manifest 到 {} 失败: {}",
                            expected_peer,
                            response_summary(other)
                        );
                    }
                }
                return;
            }
            let Some(chunk_idx) = up.in_flight.remove(&request_id) else {
                warn!("[Chunk] 未知 request_id 的响应 {:?}", request_id);
                return;
            };
            let expected_id = up.chunks[chunk_idx].id.clone();
            match &response {
                ChunkProtocolResponse::Stored { chunk_id } if *chunk_id == expected_id => {
                    up.pending.remove(&chunk_idx);
                    info!(
                        "[Upload] 分片 {} 已存储于 {} ({}/{})",
                        short_id(&expected_id),
                        peer,
                        up.total - up.pending.len(),
                        up.total
                    );
                }
                _ => {
                    if let Some(p) = up.pending.get_mut(&chunk_idx) {
                        p.in_flight = false;
                    }
                    warn!(
                        "[Upload] 推送分片 {} 至 {} 失败: {}",
                        short_id(&expected_id),
                        peer,
                        response_summary(&response)
                    );
                }
            }
        }
        PeerTaskState::ResolvingManifest(mr) => {
            let Some(peer) = mr.in_flight.remove(&request_id) else {
                warn!("[Manifest] 未知 request_id 的响应 {:?}", request_id);
                return;
            };
            if mr.resolved.is_some() {
                return;
            }
            match response {
                ChunkProtocolResponse::ManifestBlob { lookup_key, blob } => {
                    if lookup_key != mr.lookup_key {
                        warn!(
                            "[Manifest] 从 {} 收到不匹配的 lookup_key: {} != {}",
                            peer,
                            short_id(&lookup_key),
                            short_id(&mr.lookup_key)
                        );
                        mr.bad_peers.insert(peer);
                        return;
                    }
                    match open_manifest_blob(&mr.opts.md5, &blob) {
                        Ok(envelope) => {
                            info!(
                                "[Manifest] 从 {} 获取并解密 Manifest: book_id={} manifest_id={}",
                                peer, envelope.core.book_id, envelope.manifest_id
                            );
                            mr.resolved = Some((envelope, blob));
                        }
                        Err(e) => {
                            warn!(
                                "[Manifest] 来自 {} 的加密 Manifest 校验失败（疑似投毒，已忽略该节点）: {}",
                                peer, e
                            );
                            mr.bad_peers.insert(peer);
                        }
                    }
                }
                ChunkProtocolResponse::ManifestNotFound { lookup_key } => {
                    info!(
                        "[Manifest] {} 没有加密 Manifest {}",
                        peer,
                        short_id(&lookup_key)
                    );
                }
                other => {
                    warn!(
                        "[Manifest] 向 {} 请求 Manifest 失败: {}",
                        peer,
                        response_summary(&other)
                    );
                }
            }
        }
        PeerTaskState::Downloading(dl) => {
            let Some(chunk_id) = dl.in_flight.remove(&request_id) else {
                warn!("[Chunk] 未知 request_id 的响应 {:?}", request_id);
                return;
            };
            match response {
                ChunkProtocolResponse::Chunk {
                    chunk_id: resp_id,
                    data,
                } if resp_id == chunk_id => {
                    if chunk_id_of(&data) != chunk_id {
                        if let Some(p) = dl.pending.get_mut(&chunk_id) {
                            p.in_flight = false;
                            p.tried.insert(peer);
                        }
                        warn!(
                            "[Download] 分片 {} 哈希校验失败 (来自 {})",
                            short_id(&chunk_id),
                            peer
                        );
                    } else {
                        let delivered_bytes = data.len() as u64;
                        dl.pending.remove(&chunk_id);
                        dl.collected.insert(chunk_id.clone(), data);
                        dl.pending_buyer_acks.push((
                            chunk_id.clone(),
                            peer.to_string(),
                            delivered_bytes,
                        ));
                        dl.last_progress = Instant::now();
                        info!(
                            "[Download] 分片 {} 校验通过 <- {} ({}/{})",
                            short_id(&chunk_id),
                            peer,
                            dl.collected.len(),
                            dl.total
                        );
                    }
                }
                other => {
                    if let Some(p) = dl.pending.get_mut(&chunk_id) {
                        p.in_flight = false;
                        p.tried.insert(peer);
                    }
                    warn!(
                        "[Download] 从 {} 获取分片 {} 失败: {}",
                        peer,
                        short_id(&chunk_id),
                        response_summary(&other)
                    );
                }
            }
        }
        PeerTaskState::Rebalancing(rb) => {
            if let Some(job_idx) = rb.manifest_in_flight.remove(&request_id) {
                let Some(job) = rb.manifest_jobs.get_mut(job_idx) else {
                    return;
                };
                match &response {
                    ChunkProtocolResponse::ManifestStored { lookup_key }
                        if lookup_key == &job.lookup_key =>
                    {
                        job.done = true;
                        info!(
                            "[Rebalance] 加密 Manifest {} 已复制到 {}",
                            short_id(&job.lookup_key),
                            peer
                        );
                    }
                    other => {
                        job.in_flight = false;
                        warn!(
                            "[Rebalance] 复制 Manifest {} 到 {} 失败: {}",
                            short_id(&job.lookup_key),
                            peer,
                            response_summary(other)
                        );
                    }
                }
                return;
            }
            let Some(job_idx) = rb.in_flight.remove(&request_id) else {
                warn!("[Rebalance] 未知 request_id 的响应 {:?}", request_id);
                return;
            };
            let Some(job) = rb.jobs.get_mut(job_idx) else {
                return;
            };
            match response {
                ChunkProtocolResponse::Stored { chunk_id } if chunk_id == job.chunk_id => {
                    job.done = true;
                    info!("[Rebalance] 分片 {} 已推送至 {}", short_id(&chunk_id), peer);
                }
                other => {
                    job.in_flight = false;
                    warn!(
                        "[Rebalance] 推送分片 {} 至 {} 失败: {}",
                        short_id(&job.chunk_id),
                        peer,
                        response_summary(&other)
                    );
                }
            }
        }
        PeerTaskState::UploadWait { .. } => {}
        PeerTaskState::Importing { .. } => {}
        PeerTaskState::Probing(_) => {}
    }
}

fn handle_outbound_failure(
    task_state: &mut Option<PeerTaskState>,
    request_id: OutboundRequestId,
    peer: PeerId,
    error: request_response::OutboundFailure,
) {
    let fatal = matches!(
        error,
        request_response::OutboundFailure::UnsupportedProtocols
    );
    let Some(state) = task_state.as_mut() else {
        warn!("[Chunk] 出站请求失败 peer={} err={}", peer, error);
        return;
    };
    match state {
        PeerTaskState::Uploading(up) => {
            if let Some(expected_peer) = up.manifest_in_flight.remove(&request_id) {
                if let Some(p) = up.manifest_pending.get_mut(&expected_peer) {
                    p.in_flight = false;
                    if fatal {
                        p.attempts = MAX_ATTEMPTS;
                    }
                }
                warn!(
                    "[Upload] 推送 Manifest -> {} 失败: {}",
                    expected_peer, error
                );
                return;
            }
            if let Some(chunk_idx) = up.in_flight.remove(&request_id) {
                if let Some(p) = up.pending.get_mut(&chunk_idx) {
                    p.in_flight = false;
                    if fatal {
                        p.attempts = MAX_ATTEMPTS;
                    }
                }
                warn!(
                    "[Upload] 推送分片 {} -> {} 失败: {}",
                    short_id(&up.chunks[chunk_idx].id),
                    peer,
                    error
                );
            }
        }
        PeerTaskState::ResolvingManifest(mr) => {
            if let Some(expected_peer) = mr.in_flight.remove(&request_id) {
                if fatal {
                    mr.bad_peers.insert(expected_peer);
                }
                warn!(
                    "[Manifest] 请求加密 Manifest <- {} 失败: {}",
                    expected_peer, error
                );
            }
        }
        PeerTaskState::Downloading(dl) => {
            if let Some(chunk_id) = dl.in_flight.remove(&request_id) {
                if let Some(p) = dl.pending.get_mut(&chunk_id) {
                    p.in_flight = false;
                    p.tried.insert(peer);
                }
                warn!(
                    "[Download] 请求分片 {} <- {} 失败: {}",
                    short_id(&chunk_id),
                    peer,
                    error
                );
            }
        }
        PeerTaskState::Rebalancing(rb) => {
            if let Some(job_idx) = rb.manifest_in_flight.remove(&request_id) {
                if let Some(job) = rb.manifest_jobs.get_mut(job_idx) {
                    job.in_flight = false;
                    if fatal {
                        job.attempts = MAX_ATTEMPTS;
                    }
                }
                warn!("[Rebalance] 复制 Manifest -> {} 失败: {}", peer, error);
                return;
            }
            if let Some(job_idx) = rb.in_flight.remove(&request_id) {
                if let Some(job) = rb.jobs.get_mut(job_idx) {
                    job.in_flight = false;
                    if fatal {
                        job.attempts = MAX_ATTEMPTS;
                    }
                }
                warn!("[Rebalance] 推送分片 -> {} 失败: {}", peer, error);
            }
        }
        PeerTaskState::UploadWait { .. } => {}
        PeerTaskState::Importing { .. } => {}
        PeerTaskState::Probing(_) => {}
    }
}

struct PeerObservations<'a> {
    rtts: &'a HashMap<PeerId, Duration>,
    relays: &'a HashSet<PeerId>,
    provider_queue: &'a mut std::collections::VecDeque<String>,
    ledger_keypair: Option<&'a Keypair>,
}

fn drive_task(
    swarm: &mut Swarm<PeerBehaviour>,
    vault: &Vault,
    manifest_store: &ManifestStore,
    manifest_dir: &Path,
    state: &mut PeerTaskState,
    bootstraps: &[Multiaddr],
    obs: &mut PeerObservations<'_>,
) -> Result<TaskDrive> {
    match state {
        PeerTaskState::UploadWait {
            opts,
            started,
            remaining,
            results,
        } => {
            if opts.local_only {
                let file_data = fs::read(&opts.file)
                    .with_context(|| format!("读取待导入文件失败: {}", opts.file.display()))?;
                let file_size = file_data.len() as u64;
                let file_format =
                    arcanet_import::detect_book_format(&file_data, opts.file.to_str());
                let encoded = encode_book(&file_data)?;
                drop(file_data);
                let metadata = BookMetadata {
                    title: opts.title.clone(),
                    author: opts.author.clone(),
                    md5: Some(encoded.md5.clone()),
                    sha256: Some(encoded.sha256.clone()),
                    duxiu_ssid: None,
                    format: Some(file_format),
                    original_filename: opts
                        .file
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(String::from),
                    sources: vec![arcanet_core::SourceRef {
                        source: "local_upload".to_string(),
                        aacid: None,
                        filepath: Some(opts.file.display().to_string()),
                        md5: Some(encoded.md5.clone()),
                        filesize: Some(file_size),
                    }],
                };
                let envelope = ManifestEnvelope::new(encoded.manifest, metadata)?;
                let sealed = seal_manifest_blob(&envelope)?;
                manifest_store.put(&sealed.lookup_key, &sealed.blob)?;
                for chunk in &encoded.chunks {
                    vault.put_chunk(&chunk.id, &chunk.data).with_context(|| {
                        format!("写入本地分片 {} 失败（配额不足？）", short_id(&chunk.id))
                    })?;
                    obs.provider_queue.push_back(chunk.id.clone());
                }
                obs.provider_queue.push_back(sealed.lookup_key.clone());
                let json = envelope.to_json()?;
                let manifest_path = opts
                    .manifest_out
                    .clone()
                    .unwrap_or_else(|| default_manifest_path(&opts.file));
                let write_manifest = |path: &Path| -> Result<()> {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent)?;
                        }
                    }
                    fs::write(path, &json)
                        .with_context(|| format!("写入 manifest 失败: {}", path.display()))
                };
                write_manifest(&manifest_path)?;
                if let Some(store_dir) = &opts.manifest_store_dir {
                    write_manifest(&store_dir.join(format!("{}.json", envelope.core.book_id)))?;
                }
                info!(
                    "[LocalImport] 完成: book_id={} manifest_id={} md5={} chunks={} 仅存储于本机，未分发",
                    envelope.core.book_id,
                    envelope.manifest_id,
                    encoded.md5,
                    encoded.chunks.len()
                );
                results.push(UploadOutcome::success(
                    &opts.file,
                    format!(
                        "本地导入完成，book_id={}，chunks={}",
                        envelope.core.book_id,
                        encoded.chunks.len()
                    ),
                ));
                let mut remaining_items = std::mem::take(remaining);
                if !remaining_items.is_empty() {
                    let next = remaining_items.remove(0);
                    *state = PeerTaskState::UploadWait {
                        opts: next,
                        started: Instant::now(),
                        remaining: remaining_items,
                        results: std::mem::take(results),
                    };
                    return Ok(TaskDrive::Continue);
                }
                return Ok(TaskDrive::Finished(Some(upload_outcome_summary(
                    results.as_slice(),
                    true,
                ))));
            }
            let explicit_targets: Vec<PeerId> = opts
                .targets
                .iter()
                .copied()
                .filter(|p| !obs.relays.contains(p))
                .collect();
            if !opts.targets.is_empty() && explicit_targets.is_empty() {
                bail!(
                    "tasks.upload_targets 只包含中继节点；中继节点不存储书籍分片，请配置普通 peer 存储节点或留空自动选择在线 peer"
                );
            }
            // Wait until explicit targets (or at least one bootstrap relay) are connected.
            if !opts.targets.is_empty() {
                let not_ready: Vec<String> = explicit_targets
                    .iter()
                    .filter(|p| *p != swarm.local_peer_id() && !swarm.is_connected(p))
                    .map(|p| p.to_string())
                    .collect();
                if !not_ready.is_empty() {
                    if started.elapsed() > ONE_SHOT_WAIT_TIMEOUT {
                        bail!(
                            "等待上传目标节点连接超时（{} 秒），未连接: {}；请检查对方节点与引导节点是否在线",
                            ONE_SHOT_WAIT_TIMEOUT.as_secs(),
                            not_ready.join(", ")
                        );
                    }
                    return Ok(TaskDrive::Continue);
                }
            } else {
                let bootstrap_ids: Vec<PeerId> = bootstraps
                    .iter()
                    .filter_map(|addr| match addr.iter().last() {
                        Some(Protocol::P2p(id)) => Some(id),
                        _ => None,
                    })
                    .collect();
                if !bootstrap_ids.is_empty()
                    && !bootstrap_ids.iter().any(|id| swarm.is_connected(id))
                {
                    if started.elapsed() > ONE_SHOT_WAIT_TIMEOUT {
                        bail!(
                            "等待引导/中继节点连接超时（{} 秒）；请检查 network.bootstraps 配置与网络",
                            ONE_SHOT_WAIT_TIMEOUT.as_secs()
                        );
                    }
                    return Ok(TaskDrive::Continue);
                }
            }

            let local = *swarm.local_peer_id();
            let targets: Vec<PeerId> = if opts.targets.is_empty() {
                let mut peers: Vec<PeerId> = swarm
                    .connected_peers()
                    .copied()
                    .filter(|p| *p != local && !obs.relays.contains(p))
                    .collect();
                peers.sort_by_key(|p| p.to_string());
                peers
            } else {
                let mut seen = HashSet::new();
                explicit_targets
                    .iter()
                    .copied()
                    .filter(|p| *p != local && seen.insert(*p))
                    .collect()
            };

            let file_data = fs::read(&opts.file)
                .with_context(|| format!("读取待上传文件失败: {}", opts.file.display()))?;
            let file_size = file_data.len() as u64;
            let file_format = arcanet_import::detect_book_format(&file_data, opts.file.to_str());
            let encoded = encode_book(&file_data)?;
            let metadata = BookMetadata {
                title: opts.title.clone(),
                author: opts.author.clone(),
                md5: Some(encoded.md5.clone()),
                sha256: Some(encoded.sha256.clone()),
                duxiu_ssid: None,
                format: Some(file_format),
                original_filename: opts
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from),
                sources: vec![arcanet_core::SourceRef {
                    source: "local_upload".to_string(),
                    aacid: None,
                    filepath: Some(opts.file.display().to_string()),
                    md5: Some(encoded.md5.clone()),
                    filesize: Some(file_size),
                }],
            };
            drop(file_data);

            let total = encoded.chunks.len();
            let shards_per_stripe = encoded.manifest.shards_per_stripe();
            let mut nodes: Vec<PeerId> = vec![local];
            nodes.extend(targets.iter().copied());
            let mut seen_nodes = HashSet::new();
            nodes.retain(|p| seen_nodes.insert(*p));
            let min_nodes = placement::min_storage_nodes(shards_per_stripe);
            if nodes.len() < min_nodes {
                bail!(
                    "在线存储节点不足（当前 {} 个，至少需要 {} 个：本机 + {} 个普通 peer 节点；中继节点不存储书籍数据），无法分散整书；请等待更多普通 peer 节点连接",
                    nodes.len(),
                    min_nodes,
                    min_nodes.saturating_sub(1)
                );
            }
            let placement_book_id = encoded.manifest.book_id.clone();
            let mut stripe_assignments: Vec<Vec<PeerId>> =
                Vec::with_capacity(encoded.manifest.stripes.len());
            for stripe_index in 0..encoded.manifest.stripes.len() {
                let assigned = placement::assign_stripe(
                    &placement_book_id,
                    stripe_index,
                    &nodes,
                    shards_per_stripe,
                )
                .ok_or_else(|| anyhow::anyhow!("分片放置失败：在线节点不足"))?;
                stripe_assignments.push(assigned);
            }

            let mut pending = HashMap::new();
            let mut local_count = 0usize;
            for (idx, chunk) in encoded.chunks.iter().enumerate() {
                let stripe_index = idx / shards_per_stripe;
                let shard_index = idx % shards_per_stripe;
                let target = stripe_assignments[stripe_index][shard_index];
                if target == local {
                    vault.put_chunk(&chunk.id, &chunk.data).with_context(|| {
                        format!("写入本地分片 {} 失败（配额不足？）", short_id(&chunk.id))
                    })?;
                    announce_chunk(&mut swarm.behaviour_mut().kademlia, &chunk.id);
                    local_count += 1;
                    info!(
                        "[Upload] 本地存储分片 {} ({} 字节)",
                        short_id(&chunk.id),
                        chunk.data.len()
                    );
                } else {
                    pending.insert(
                        idx,
                        PendingPut {
                            peer: target,
                            attempts: 0,
                            in_flight: false,
                        },
                    );
                }
            }
            let remote_count = pending.len();
            info!(
                "[Upload] 开始: book_id={} 共 {} 个分片，分布到 {} 个节点（本地 {} / 远端 {}）",
                short_id(&encoded.manifest.book_id),
                total,
                nodes.len(),
                local_count,
                remote_count
            );

            let manifest_blob = None;
            let manifest_targets: Vec<PeerId> =
                nodes.iter().copied().filter(|p| *p != local).collect();
            *state = PeerTaskState::Uploading(UploadSending {
                opts: opts.clone(),
                manifest: encoded.manifest,
                metadata,
                chunks: encoded.chunks,
                pending,
                in_flight: HashMap::new(),
                total,
                manifest_targets,
                manifest_blob,
                manifest_pending: HashMap::new(),
                manifest_in_flight: HashMap::new(),
                remaining: std::mem::take(remaining),
                results: std::mem::take(results),
            });
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Uploading(up) => {
            // Phase 1: push all chunks.
            if !up.pending.is_empty() {
                if let Some((idx, p)) = up
                    .pending
                    .iter()
                    .find(|(_, p)| !p.in_flight && p.attempts >= MAX_ATTEMPTS)
                {
                    let chunk_id = up.chunks[*idx].id.clone();
                    let peer = p.peer;
                    let attempts = p.attempts;
                    bail!(
                        "分片 {} 推送到 {} 连续失败 {} 次",
                        short_id(&chunk_id),
                        peer,
                        attempts
                    );
                }

                let mut to_send: Vec<(usize, PeerId)> = up
                    .pending
                    .iter()
                    .filter(|(_, p)| {
                        !p.in_flight && p.attempts < MAX_ATTEMPTS && swarm.is_connected(&p.peer)
                    })
                    .map(|(idx, p)| (*idx, p.peer))
                    .collect();
                to_send.sort_by_key(|(idx, _)| *idx);

                let provider = ZeroCostPaymentProvider;
                for (idx, peer) in to_send {
                    let request = ChunkProtocolRequest::Put {
                        chunk_id: up.chunks[idx].id.clone(),
                        data: up.chunks[idx].data.clone(),
                        voucher: provider.authorize(),
                    };
                    let request_id = swarm.behaviour_mut().chunk.send_request(&peer, request);
                    if let Some(p) = up.pending.get_mut(&idx) {
                        p.in_flight = true;
                        p.attempts += 1;
                        let attempts = p.attempts;
                        up.in_flight.insert(request_id, idx);
                        info!(
                            "[Upload] -> {} 发送分片 {} (第 {} 次尝试)",
                            peer,
                            short_id(&up.chunks[idx].id),
                            attempts
                        );
                    }
                }
                return Ok(TaskDrive::Continue);
            }

            // Phase 2: seal + publish the encrypted manifest, then replicate it.
            if up.manifest_blob.is_none() {
                let manifest_path = up
                    .opts
                    .manifest_out
                    .clone()
                    .unwrap_or_else(|| default_manifest_path(&up.opts.file));
                let envelope = ManifestEnvelope::new(up.manifest.clone(), up.metadata.clone())?;
                let sealed = seal_manifest_blob(&envelope)?;
                manifest_store.put(&sealed.lookup_key, &sealed.blob)?;
                announce_manifest(&mut swarm.behaviour_mut().kademlia, &sealed.lookup_key);
                let json = envelope.to_json()?;
                let write_manifest = |path: &Path| -> Result<()> {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent)?;
                        }
                    }
                    fs::write(path, &json)
                        .with_context(|| format!("写入 manifest 失败: {}", path.display()))
                };
                write_manifest(&manifest_path)?;
                if let Some(store_dir) = &up.opts.manifest_store_dir {
                    let store_path = store_dir.join(format!("{}.json", up.manifest.book_id));
                    write_manifest(&store_path)?;
                }
                for target in &up.manifest_targets {
                    up.manifest_pending.insert(
                        *target,
                        PendingPut {
                            peer: *target,
                            attempts: 0,
                            in_flight: false,
                        },
                    );
                }
                info!(
                    "[Upload] 分片完成，Manifest 已本地发布: book_id={} manifest_id={} lookup_key={} 待复制到 {} 个节点 manifest={}",
                    up.manifest.book_id,
                    envelope.manifest_id,
                    short_id(&sealed.lookup_key),
                    up.manifest_targets.len(),
                    manifest_path.display()
                );
                up.manifest_blob = Some((sealed.lookup_key, sealed.blob));
            }

            if let Some((_, p)) = up
                .manifest_pending
                .iter()
                .find(|(_, p)| !p.in_flight && p.attempts >= MAX_ATTEMPTS)
            {
                bail!("加密 Manifest 复制到 {} 连续失败 {} 次", p.peer, p.attempts);
            }

            let manifest_to_send: Vec<PeerId> = up
                .manifest_pending
                .iter()
                .filter(|(_, p)| {
                    !p.in_flight && p.attempts < MAX_ATTEMPTS && swarm.is_connected(&p.peer)
                })
                .map(|(peer, _)| *peer)
                .collect();
            if let Some((lookup_key, blob)) = up.manifest_blob.clone() {
                let provider = ZeroCostPaymentProvider;
                for peer in manifest_to_send {
                    let request = ChunkProtocolRequest::PutManifest {
                        lookup_key: lookup_key.clone(),
                        blob: blob.clone(),
                        voucher: provider.authorize(),
                    };
                    let request_id = swarm.behaviour_mut().chunk.send_request(&peer, request);
                    if let Some(p) = up.manifest_pending.get_mut(&peer) {
                        p.in_flight = true;
                        p.attempts += 1;
                        let attempts = p.attempts;
                        up.manifest_in_flight.insert(request_id, peer);
                        info!(
                            "[Upload] -> {} 复制加密 Manifest {} (第 {} 次尝试)",
                            peer,
                            short_id(&lookup_key),
                            attempts
                        );
                    }
                }
            }

            if up.manifest_pending.is_empty() && up.manifest_in_flight.is_empty() {
                info!(
                    "[Upload] 完成: book_id={} chunks={} Manifest 已复制到 {} 个节点",
                    up.manifest.book_id,
                    up.total,
                    up.manifest_targets.len()
                );
                if std::env::var("ARCANET_LEDGER_ENABLED")
                    .map(|value| value == "1")
                    .unwrap_or(false)
                {
                    let relay = bootstraps
                        .iter()
                        .filter_map(|addr| match addr.iter().last() {
                            Some(Protocol::P2p(id)) => Some(id),
                            _ => None,
                        })
                        .find(|id| swarm.is_connected(id));
                    if let Some(relay) = relay {
                        let mut seen_files = HashSet::new();
                        let batches = send_ledger_manifest_registrations(
                            &mut swarm.behaviour_mut().ledger,
                            relay,
                            manifest_dir,
                            &mut seen_files,
                            1,
                        );
                        if batches > 0 {
                            info!("[Ledger] 上传完成，已发送 {} 批 Manifest 自动登记", batches);
                        }
                    }
                }
                up.results.push(UploadOutcome::success(
                    &up.opts.file,
                    format!(
                        "book_id={}，chunks={}，Manifest 节点={}",
                        up.manifest.book_id,
                        up.total,
                        up.manifest_targets.len()
                    ),
                ));
                let mut remaining = std::mem::take(&mut up.remaining);
                if !remaining.is_empty() {
                    let next = remaining.remove(0);
                    info!(
                        "[Upload] 批量上传继续下一个文件（剩余 {} 个）: {}",
                        remaining.len() + 1,
                        next.file.display()
                    );
                    *state = PeerTaskState::UploadWait {
                        opts: next,
                        started: Instant::now(),
                        remaining,
                        results: std::mem::take(&mut up.results),
                    };
                    return Ok(TaskDrive::Continue);
                }
                return Ok(TaskDrive::Finished(Some(upload_outcome_summary(
                    up.results.as_slice(),
                    false,
                ))));
            }
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::ResolvingManifest(mr) => {
            if let Some((envelope, blob)) = mr.resolved.take() {
                manifest_store.put(&mr.lookup_key, &blob)?;
                announce_manifest(&mut swarm.behaviour_mut().kademlia, &mr.lookup_key);
                write_manifest_file(manifest_dir, &envelope)?;
                info!(
                    "[Manifest] 已缓存并发布 Manifest: book_id={} manifest_id={} lookup_key={}",
                    envelope.core.book_id,
                    envelope.manifest_id,
                    short_id(&mr.lookup_key)
                );
                let output = mr.opts.output.clone();
                let expected_md5 = mr.opts.md5.clone();
                let dl = download_run_from_envelope(output, envelope, Some(expected_md5))?;
                *state = PeerTaskState::Downloading(dl);
                return Ok(TaskDrive::Continue);
            }

            if mr.started.elapsed() > MANIFEST_RESOLVE_TIMEOUT {
                bail!(
                    "未找到持有 MD5 {} 的加密 Manifest 的节点（该书可能未被导入/发布，或提供方均离线）",
                    mr.opts.md5
                );
            }

            if bootstraps.is_empty()
                && swarm.connected_peers().next().is_none()
                && mr.providers.is_empty()
                && mr.in_flight.is_empty()
            {
                bail!(
                    "未找到 MD5 {} 对应的 Manifest：本地没有该 manifest，且未配置引导节点 network.bootstraps（也没有可连接节点）；请先在设置中配置引导节点并确认该文件已发布到网络",
                    mr.opts.md5
                );
            }

            let now = Instant::now();
            if mr
                .last_provider_query
                .is_none_or(|t| now.duration_since(t) >= MANIFEST_PROVIDER_RETRY)
                && mr.provider_queries.is_empty()
            {
                let query_id = swarm
                    .behaviour_mut()
                    .kademlia
                    .get_providers(kad::RecordKey::new(&mr.lookup_key.as_bytes()));
                mr.provider_queries.insert(query_id);
                mr.last_provider_query = Some(now);
                info!(
                    "[Manifest] 查询加密 Manifest {} 的 provider",
                    short_id(&mr.lookup_key)
                );
            }

            let local = *swarm.local_peer_id();
            let mut candidates: Vec<PeerId> = swarm
                .connected_peers()
                .copied()
                .filter(|p| *p != local && !mr.bad_peers.contains(p))
                .collect();
            candidates.sort_by_key(|p| p.to_string());
            for provider in &mr.providers {
                if *provider == local || mr.bad_peers.contains(provider) {
                    continue;
                }
                if !swarm.is_connected(provider) {
                    let opts = DialOpts::peer_id(*provider)
                        .addresses(Vec::new())
                        .extend_addresses_through_behaviour()
                        .build();
                    if let Err(e) = swarm.dial(opts) {
                        warn!("[Manifest] 拨号 provider {} 失败: {}", provider, e);
                    }
                }
                if !candidates.contains(provider) {
                    candidates.push(*provider);
                }
            }

            let mut budget = 8usize.saturating_sub(mr.in_flight.len());
            if budget > 0 {
                for peer in candidates {
                    if budget == 0 {
                        break;
                    }
                    if mr.in_flight.values().any(|p| *p == peer) {
                        continue;
                    }
                    let retry_ok = mr
                        .last_requested
                        .get(&peer)
                        .is_none_or(|t| now.duration_since(*t) >= MANIFEST_REQUEST_RETRY);
                    if !retry_ok || !swarm.is_connected(&peer) {
                        continue;
                    }
                    let request = ChunkProtocolRequest::GetManifest {
                        lookup_key: mr.lookup_key.clone(),
                        voucher: ZeroCostPaymentProvider.authorize(),
                    };
                    let request_id = swarm.behaviour_mut().chunk.send_request(&peer, request);
                    mr.in_flight.insert(request_id, peer);
                    mr.last_requested.insert(peer, now);
                    budget -= 1;
                    info!(
                        "[Manifest] <- {} 请求加密 Manifest {}",
                        peer,
                        short_id(&mr.lookup_key)
                    );
                }
            }

            if mr.providers.is_empty() && mr.in_flight.is_empty() && !mr.wait_logged {
                mr.wait_logged = true;
                info!(
                    "[Manifest] 暂无已知 provider，等待节点连接后继续查找 {}",
                    short_id(&mr.lookup_key)
                );
            }
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Downloading(dl) => {
            if let Some(error) = dl.ledger_failure.take() {
                bail!("账本下载托管失败: {error}");
            }
            if dl.ledger_download_id.is_some()
                && !dl.ledger_open_confirmed
                && dl
                    .ledger_open_sent_at
                    .is_some_and(|sent| sent.elapsed() > Duration::from_secs(20))
            {
                bail!("账本下载托管确认超时，已中止下载");
            }
            if !dl.initialized {
                dl.initialized = true;
                let ids: Vec<String> = dl.pending.keys().cloned().collect();
                for id in ids {
                    match vault.get_chunk(&id) {
                        Ok(Some(data)) => {
                            dl.pending.remove(&id);
                            let len = data.len();
                            dl.collected.insert(id.clone(), data);
                            dl.last_progress = Instant::now();
                            info!("[Download] 本地命中分片 {} ({} 字节)", short_id(&id), len);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            warn!("[Download] 读取本地分片 {} 失败: {}", short_id(&id), e)
                        }
                    }
                }
                info!(
                    "[Download] 本地命中 {}/{} 个分片",
                    dl.collected.len(),
                    dl.total
                );
            }
            // Only fetch chunks that are still needed to reach K shards per stripe.
            // This lets downloads succeed when some storage nodes are offline, and
            // keeps fully local downloads free (no escrow is opened).
            let needed = dl.needed_ids();
            let before = dl.pending.len();
            dl.pending.retain(|id, _| needed.contains(id));
            if dl.pending.len() < before {
                info!(
                    "[Download] 已满足各条带恢复所需分片数，跳过 {} 个多余分片（待取 {}）",
                    before - dl.pending.len(),
                    dl.pending.len()
                );
            }

            let ledger_enabled = std::env::var("ARCANET_LEDGER_ENABLED")
                .map(|value| value == "1")
                .unwrap_or(false);
            if ledger_enabled && dl.ledger_download_id.is_none() && !dl.pending.is_empty() {
                let relay = bootstraps
                    .iter()
                    .filter_map(|addr| match addr.iter().last() {
                        Some(Protocol::P2p(id)) => Some(id),
                        _ => None,
                    })
                    .find(|id| swarm.is_connected(id));
                if let Some(relay) = relay {
                    let local = swarm.local_peer_id().to_string();
                    let nonce = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(1);
                    let download_id =
                        blake3::hash(format!("{local}|{}|{nonce}", dl.manifest_id).as_bytes())
                            .to_hex()
                            .to_string()[..32]
                            .to_string();
                    let request_id = swarm.behaviour_mut().ledger.send_request(
                        &relay,
                        LedgerRequest::OpenDownload {
                            book_size: dl.manifest.original_size,
                            download_id: download_id.clone(),
                            book_id: Some(dl.manifest.book_id.clone()),
                        },
                    );
                    dl.ledger_download_id = Some(download_id);
                    dl.ledger_relay = Some(relay);
                    dl.ledger_open_request = Some(request_id);
                    dl.ledger_open_sent_at = Some(Instant::now());
                }
            }
            if dl.ledger_open_confirmed {
                if let (Some(download_id), Some(relay)) =
                    (dl.ledger_download_id.clone(), dl.ledger_relay)
                {
                    if !dl.pending_buyer_acks.is_empty() {
                        let local = swarm.local_peer_id().to_string();
                        for (chunk_id, provider_id, bytes) in
                            std::mem::take(&mut dl.pending_buyer_acks)
                        {
                            let payload = ledger_protocol::buyer_ack_payload(
                                &download_id,
                                &local,
                                &chunk_id,
                                &provider_id,
                                bytes,
                            );
                            let buyer_signature = obs
                                .ledger_keypair
                                .and_then(|keypair| keypair.sign(&payload).ok())
                                .unwrap_or_default();
                            let ack = arcanet_ledger::BuyerChunkAck {
                                download_id: download_id.clone(),
                                buyer: local.clone(),
                                chunk_id,
                                provider_id,
                                bytes,
                                buyer_signature,
                            };
                            dl.ledger_acks.push(ack.clone());
                            let _ = swarm
                                .behaviour_mut()
                                .ledger
                                .send_request(&relay, LedgerRequest::SubmitBuyerAck(ack));
                        }
                    }
                }
            }

            if dl.pending.is_empty() {
                if dl.ledger_download_id.is_some() && !dl.ledger_open_confirmed {
                    return Ok(TaskDrive::Continue);
                }
                let plaintext = decode_book(&dl.manifest, &dl.collected)?;
                if let Some(expected) = &dl.expected_md5 {
                    let actual = md5_hex(&plaintext);
                    if actual != *expected {
                        bail!("还原文件 MD5 校验失败: 请求 {}，实际 {}", expected, actual);
                    }
                }
                let output = resolve_download_output(
                    &dl.opts.output,
                    &plaintext,
                    &dl.manifest,
                    &dl.metadata,
                    dl.expected_md5.as_deref(),
                );
                if let Some(parent) = output.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                let tmp = PathBuf::from(format!("{}.part", output.display()));
                fs::write(&tmp, &plaintext)?;
                if output.exists() {
                    fs::remove_file(&output)?;
                }
                fs::rename(&tmp, &output)
                    .with_context(|| format!("写入输出文件失败: {}", output.display()))?;
                info!(
                    "[Download] 完成: book_id={} manifest_id={} size={} chunks={} output={}",
                    dl.manifest.book_id,
                    dl.manifest_id,
                    plaintext.len(),
                    dl.total,
                    output.display()
                );
                if let (Some(download_id), Some(relay)) =
                    (dl.ledger_download_id.clone(), dl.ledger_relay)
                {
                    if !dl.ledger_settled {
                        let _ = swarm.behaviour_mut().ledger.send_request(
                            &relay,
                            LedgerRequest::SettleDownload {
                                download_id,
                                acks: dl.ledger_acks.clone(),
                            },
                        );
                        dl.ledger_settled = true;
                    }
                }
                return Ok(TaskDrive::Finished(None));
            }

            if dl.last_progress.elapsed() > DOWNLOAD_STALL_TIMEOUT {
                bail!(
                    "下载长时间无进展（{} 秒内未获取到新分片）",
                    dl.last_progress.elapsed().as_secs()
                );
            }

            let mut connected: Vec<PeerId> = swarm
                .connected_peers()
                .copied()
                .filter(|p| !obs.relays.contains(p))
                .collect();
            // Prefer peers with the lowest measured ping RTT so a slow/lossy relay
            // or far-away node does not block fast direct peers.
            connected.sort_by_key(|p| {
                (
                    obs.rtts
                        .get(p)
                        .copied()
                        .unwrap_or_else(|| Duration::from_secs(3600)),
                    p.to_string(),
                )
            });
            if connected.is_empty() {
                return Ok(TaskDrive::Continue);
            }

            // When every connected peer has already been tried for a chunk,
            // ask the Kademlia DHT who provides it.
            let query_ids: Vec<String> = dl
                .pending
                .iter()
                .filter(|(id, p)| {
                    !p.in_flight
                        && connected.iter().all(|c| p.tried.contains(c))
                        && !dl.provider_tried_queries.contains(*id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in query_ids {
                let query_id = swarm
                    .behaviour_mut()
                    .kademlia
                    .get_providers(kad::RecordKey::new(&id.as_bytes()));
                dl.provider_queries.insert(query_id, id.clone());
                dl.provider_tried_queries.insert(id.clone());
                info!("[Download] 查询分片 {} 的 provider", short_id(&id));
            }

            let mut budget = MAX_INFLIGHT_FETCH.saturating_sub(dl.in_flight.len());
            if budget == 0 {
                return Ok(TaskDrive::Continue);
            }
            let provider = ZeroCostPaymentProvider;
            let k = dl.manifest.erasure.data_shards as usize;
            let stripes = dl.manifest.stripes.clone();

            // Per-stripe scheduling: only request as many missing shards as each
            // stripe still needs to reach K, and rotate candidates so that chunks
            // held by offline nodes do not block the ones held by online nodes.
            for stripe in &stripes {
                if budget == 0 {
                    break;
                }
                let mut seen = HashSet::new();
                let mut present = 0usize;
                let mut active = 0usize;
                let mut candidates: Vec<(u32, String)> = Vec::new();
                for id in stripe {
                    if !seen.insert(id.as_str()) {
                        continue;
                    }
                    if dl.collected.contains_key(id) {
                        present += 1;
                        continue;
                    }
                    if let Some(p) = dl.pending.get(id) {
                        if p.in_flight {
                            active += 1;
                        } else {
                            candidates.push((p.attempts, id.clone()));
                        }
                    }
                }
                if present >= k {
                    continue;
                }
                let needed_slots = k.saturating_sub(present + active);
                if needed_slots == 0 {
                    continue;
                }
                // Prefer candidates that have been attempted least so far.
                candidates.sort();
                for (_, id) in candidates.into_iter().take(needed_slots) {
                    if budget == 0 {
                        break;
                    }
                    // Prefer the fastest connected peer that has not been tried for
                    // this chunk yet.
                    let peer = {
                        let Some(p) = dl.pending.get_mut(&id) else {
                            continue;
                        };
                        match connected.iter().copied().find(|c| !p.tried.contains(c)) {
                            Some(candidate) => candidate,
                            None => {
                                p.tried.clear();
                                connected[0]
                            }
                        }
                    };
                    let request = ChunkProtocolRequest::Get(ChunkRequest {
                        chunk_id: id.clone(),
                        voucher: provider.authorize(),
                    });
                    let request_id = swarm.behaviour_mut().chunk.send_request(&peer, request);
                    if let Some(p) = dl.pending.get_mut(&id) {
                        p.in_flight = true;
                        p.attempts += 1;
                        p.tried.insert(peer);
                        let attempts = p.attempts;
                        dl.in_flight.insert(request_id, id.clone());
                        budget -= 1;
                        info!(
                            "[Download] <- {} 请求分片 {} (第 {} 次尝试)",
                            peer,
                            short_id(&id),
                            attempts
                        );
                    }
                }
            }
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Rebalancing(rb) => {
            let local = *swarm.local_peer_id();
            if !rb.initialized {
                let mut nodes: Vec<PeerId> = vec![local];
                for peer in swarm.connected_peers().copied() {
                    if !obs.relays.contains(&peer) && !nodes.contains(&peer) {
                        nodes.push(peer);
                    }
                }
                let min_nodes = placement::min_storage_nodes(4);
                if nodes.len() < min_nodes {
                    if swarm.connected_peers().next().is_some() && nodes.len() == 1 {
                        bail!(
                            "当前连接节点均为中继节点（或识别中）；中继节点不存储书籍数据，请连接至少 {} 个普通 peer 存储节点后再执行 Rebalance",
                            min_nodes.saturating_sub(1)
                        );
                    }
                    if bootstraps.is_empty() && nodes.len() == 1 {
                        bail!(
                            "在线存储节点不足（当前 1 个，至少需要 {} 个），且未配置引导节点 network.bootstraps；请先在设置中配置引导节点或启动其他节点",
                            min_nodes
                        );
                    }
                    if rb.wait_since.is_none() {
                        rb.wait_since = Some(Instant::now());
                    }
                    if rb
                        .wait_since
                        .is_some_and(|t| t.elapsed() > ONE_SHOT_WAIT_TIMEOUT)
                    {
                        bail!(
                            "等待在线存储节点超时（{} 秒）：当前 {} 个，至少需要 {} 个（本机 + {} 个在线节点）",
                            ONE_SHOT_WAIT_TIMEOUT.as_secs(),
                            nodes.len(),
                            min_nodes,
                            min_nodes.saturating_sub(1)
                        );
                    }
                    if rb.wait_logged != Some(nodes.len()) {
                        info!(
                            "[Rebalance] 等待在线存储节点：当前 {} 个，至少需要 {} 个（本机 + {} 个在线节点）",
                            nodes.len(),
                            min_nodes,
                            min_nodes.saturating_sub(1)
                        );
                        rb.wait_logged = Some(nodes.len());
                    }
                    return Ok(TaskDrive::Continue);
                }
                rb.wait_logged = None;
                rb.wait_since = None;

                let mut manifest_files: Vec<PathBuf> = fs::read_dir(&rb.opts.manifests_dir)
                    .with_context(|| {
                        format!(
                            "读取 manifests 目录失败: {}",
                            rb.opts.manifests_dir.display()
                        )
                    })?
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
                    .collect();
                manifest_files.sort();
                if let Some(limit) = rb.opts.limit {
                    manifest_files.truncate(limit);
                }
                let manifest_count = manifest_files.len();
                let mut jobs_map: HashMap<(String, PeerId), RebalanceJob> = HashMap::new();
                let mut manifest_jobs_map: HashMap<(String, PeerId), RebalanceManifestJob> =
                    HashMap::new();
                let mut manifest_blobs: HashMap<String, Vec<u8>> = HashMap::new();
                let mut keep_local: HashSet<String> = HashSet::new();
                for path in manifest_files {
                    let Ok(json) = fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(envelope) = ManifestEnvelope::from_json(&json) else {
                        continue;
                    };
                    if !rb.opts.dry_run && envelope.metadata.md5.is_some() {
                        match seal_manifest_blob(&envelope) {
                            Ok(sealed) => {
                                if !manifest_blobs.contains_key(&sealed.lookup_key) {
                                    manifest_store.put(&sealed.lookup_key, &sealed.blob)?;
                                    for target in &nodes {
                                        if *target == local {
                                            continue;
                                        }
                                        manifest_jobs_map
                                            .entry((sealed.lookup_key.clone(), *target))
                                            .or_insert(RebalanceManifestJob {
                                                lookup_key: sealed.lookup_key.clone(),
                                                target: *target,
                                                attempts: 0,
                                                in_flight: false,
                                                done: false,
                                                failed: false,
                                            });
                                    }
                                    manifest_blobs.insert(sealed.lookup_key.clone(), sealed.blob);
                                }
                            }
                            Err(e) => warn!(
                                "[Rebalance] 加密 {} 的 Manifest 失败: {}",
                                path.display(),
                                e
                            ),
                        }
                    }
                    let core = &envelope.core;
                    let shards_per_stripe = core.shards_per_stripe();
                    for (stripe_index, stripe) in core.stripes.iter().enumerate() {
                        let Some(assigned) = placement::assign_stripe(
                            &core.book_id,
                            stripe_index,
                            &nodes,
                            shards_per_stripe,
                        ) else {
                            continue;
                        };
                        for (shard_index, chunk_id) in stripe.iter().enumerate() {
                            let target = assigned[shard_index];
                            if target == local {
                                keep_local.insert(chunk_id.clone());
                                continue;
                            }
                            if !vault.contains(chunk_id)? {
                                continue;
                            }
                            if jobs_map.contains_key(&(chunk_id.clone(), target)) {
                                continue;
                            }
                            let Some(data) = vault.get_chunk(chunk_id)? else {
                                continue;
                            };
                            jobs_map.insert(
                                (chunk_id.clone(), target),
                                RebalanceJob {
                                    chunk_id: chunk_id.clone(),
                                    target,
                                    attempts: 0,
                                    in_flight: false,
                                    done: false,
                                    failed: false,
                                    size: data.len() as u64,
                                },
                            );
                        }
                    }
                }
                let mut jobs: Vec<RebalanceJob> = jobs_map.into_values().collect();
                jobs.sort_by(|a, b| {
                    a.chunk_id
                        .cmp(&b.chunk_id)
                        .then_with(|| a.target.to_string().cmp(&b.target.to_string()))
                });
                let unique_sizes: HashMap<&str, u64> =
                    jobs.iter().map(|j| (j.chunk_id.as_str(), j.size)).collect();
                let total_bytes: u64 = unique_sizes.values().sum();
                let mut manifest_jobs: Vec<RebalanceManifestJob> =
                    manifest_jobs_map.into_values().collect();
                manifest_jobs.sort_by(|a, b| {
                    a.lookup_key
                        .cmp(&b.lookup_key)
                        .then_with(|| a.target.to_string().cmp(&b.target.to_string()))
                });
                let manifest_copy_count = manifest_jobs.len();
                rb.keep_local = keep_local;
                rb.jobs = jobs;
                rb.manifest_jobs = manifest_jobs;
                rb.manifest_blobs = manifest_blobs;
                rb.initialized = true;
                info!(
                    "[Rebalance] 计划: 扫描 {} 个 manifest，需推送 {} 个分片到 {} 个节点，复制 {} 个加密 Manifest 任务，本地预计释放 {} 字节 (dry_run={})",
                    manifest_count,
                    rb.jobs.len(),
                    nodes.len(),
                    manifest_copy_count,
                    total_bytes,
                    rb.opts.dry_run
                );
                if rb.opts.dry_run {
                    println!(
                        "[Rebalance][dry-run] 扫描 {} 个 manifest，可推送 {} 个分片，预计本地释放 {} 字节",
                        manifest_count,
                        rb.jobs.len(),
                        total_bytes
                    );
                    return Ok(TaskDrive::Finished(None));
                }
            }

            for job in rb.jobs.iter_mut() {
                if !job.in_flight && !job.done && !job.failed && job.attempts >= MAX_ATTEMPTS {
                    job.failed = true;
                }
            }
            for job in rb.manifest_jobs.iter_mut() {
                if !job.in_flight && !job.done && !job.failed && job.attempts >= MAX_ATTEMPTS {
                    job.failed = true;
                }
            }

            let mut budget = MAX_INFLIGHT_FETCH.saturating_sub(rb.in_flight.len());
            if budget > 0 {
                let candidates: Vec<usize> = rb
                    .jobs
                    .iter()
                    .enumerate()
                    .filter(|(_, job)| {
                        !job.in_flight
                            && !job.done
                            && !job.failed
                            && job.attempts < MAX_ATTEMPTS
                            && swarm.is_connected(&job.target)
                    })
                    .map(|(i, _)| i)
                    .collect();
                let provider = ZeroCostPaymentProvider;
                for idx in candidates {
                    if budget == 0 {
                        break;
                    }
                    let (chunk_id, target, attempt) = {
                        let job = &rb.jobs[idx];
                        (job.chunk_id.clone(), job.target, job.attempts + 1)
                    };
                    let Some(data) = vault.get_chunk(&chunk_id)? else {
                        rb.jobs[idx].failed = true;
                        rb.failed += 1;
                        continue;
                    };
                    let request = ChunkProtocolRequest::Put {
                        chunk_id: chunk_id.clone(),
                        data,
                        voucher: provider.authorize(),
                    };
                    let request_id = swarm.behaviour_mut().chunk.send_request(&target, request);
                    {
                        let job = &mut rb.jobs[idx];
                        job.in_flight = true;
                        job.attempts = attempt;
                    }
                    rb.in_flight.insert(request_id, idx);
                    budget -= 1;
                    if attempt == 1 || attempt % 5 == 0 {
                        info!(
                            "[Rebalance] -> {} 推送分片 {} (第 {} 次)",
                            target,
                            short_id(&chunk_id),
                            attempt
                        );
                    }
                }
            }

            // Replicate encrypted manifests to the same storage nodes.
            let mut manifest_budget =
                MAX_INFLIGHT_FETCH.saturating_sub(rb.in_flight.len() + rb.manifest_in_flight.len());
            if manifest_budget > 0 {
                let candidates: Vec<usize> = rb
                    .manifest_jobs
                    .iter()
                    .enumerate()
                    .filter(|(_, job)| {
                        !job.in_flight
                            && !job.done
                            && !job.failed
                            && job.attempts < MAX_ATTEMPTS
                            && swarm.is_connected(&job.target)
                    })
                    .map(|(i, _)| i)
                    .collect();
                let provider = ZeroCostPaymentProvider;
                for idx in candidates {
                    if manifest_budget == 0 {
                        break;
                    }
                    let (lookup_key, target, attempt) = {
                        let job = &rb.manifest_jobs[idx];
                        (job.lookup_key.clone(), job.target, job.attempts + 1)
                    };
                    let Some(blob) = rb.manifest_blobs.get(&lookup_key).cloned() else {
                        rb.manifest_jobs[idx].failed = true;
                        continue;
                    };
                    let request = ChunkProtocolRequest::PutManifest {
                        lookup_key: lookup_key.clone(),
                        blob,
                        voucher: provider.authorize(),
                    };
                    let request_id = swarm.behaviour_mut().chunk.send_request(&target, request);
                    {
                        let job = &mut rb.manifest_jobs[idx];
                        job.in_flight = true;
                        job.attempts = attempt;
                    }
                    rb.manifest_in_flight.insert(request_id, idx);
                    manifest_budget -= 1;
                    if attempt == 1 || attempt % 5 == 0 {
                        info!(
                            "[Rebalance] -> {} 复制加密 Manifest {} (第 {} 次)",
                            target,
                            short_id(&lookup_key),
                            attempt
                        );
                    }
                }
            }

            let chunks_done =
                rb.jobs.iter().all(|job| job.done || job.failed) && rb.in_flight.is_empty();
            let manifests_done = rb.manifest_jobs.iter().all(|job| job.done || job.failed)
                && rb.manifest_in_flight.is_empty();
            if chunks_done && manifests_done {
                let mut pushed_ids: HashSet<String> = HashSet::new();
                let mut failed_ids: HashSet<String> = HashSet::new();
                for job in &rb.jobs {
                    if job.done {
                        pushed_ids.insert(job.chunk_id.clone());
                    }
                    if job.failed {
                        failed_ids.insert(job.chunk_id.clone());
                    }
                }
                let failed_jobs = rb.jobs.iter().filter(|j| j.failed).count();
                let mut freed = 0u64;
                let mut removed = 0usize;
                for chunk_id in &pushed_ids {
                    if failed_ids.contains(chunk_id) || rb.keep_local.contains(chunk_id) {
                        continue;
                    }
                    if let Some(data) = vault.get_chunk(chunk_id)? {
                        let size = data.len() as u64;
                        vault.remove_chunk(chunk_id)?;
                        stop_announce_chunk(&mut swarm.behaviour_mut().kademlia, chunk_id);
                        freed += size;
                        removed += 1;
                    }
                }
                let manifest_failed = rb.manifest_jobs.iter().filter(|j| j.failed).count();
                let manifest_done = rb.manifest_jobs.iter().filter(|j| j.done).count();
                rb.freed_bytes = freed;
                rb.pushed = removed;
                rb.failed = failed_jobs;
                info!(
                    "[Rebalance] 完成: 成功推送并释放本地 {} 个分片（任务 {} 个），失败 {} 个，本地释放 {} 字节；加密 Manifest 复制成功 {}/{}，失败 {}；Vault 用量 {} / {} 字节",
                    removed,
                    rb.jobs.len(),
                    failed_jobs,
                    freed,
                    manifest_done,
                    rb.manifest_jobs.len(),
                    manifest_failed,
                    vault.usage_bytes()?,
                    vault.quota_bytes()
                );
                println!(
                    "[Rebalance] 完成: 成功推送并释放本地 {} 个分片，失败 {} 个，本地释放 {} 字节；Manifest 复制成功 {}/{}",
                    removed,
                    failed_jobs,
                    freed,
                    manifest_done,
                    rb.manifest_jobs.len()
                );
                return Ok(TaskDrive::Finished(None));
            }
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Importing { opts, status } => {
            let import_opts = opts.import.clone();
            let share = opts.share;
            let dry_run = import_opts.dry_run;
            let progress_status = status.clone();
            let report = arcanet_import::run_import_with_progress(
                manifest_dir,
                vault,
                import_opts,
                |progress| {
                    if let Some(status) = &progress_status {
                        let stats = (vault.chunk_count().ok(), vault.usage_bytes().ok());
                        if let Ok(mut guard) = status.lock() {
                            guard.task_progress = Some(progress.clone().into());
                            if let (Some(c), Some(u)) = stats {
                                guard.vault_chunk_count = Some(c);
                                guard.vault_usage_bytes = Some(u);
                            }
                        }
                    }
                },
            )?;
            if !report.imported_books.is_empty()
                && std::env::var("ARCANET_LEDGER_ENABLED")
                    .map(|value| value == "1")
                    .unwrap_or(false)
            {
                let relay = bootstraps
                    .iter()
                    .filter_map(|addr| match addr.iter().last() {
                        Some(Protocol::P2p(id)) => Some(id),
                        _ => None,
                    })
                    .find(|id| swarm.is_connected(id));
                if let Some(relay) = relay {
                    let books = report.imported_books.clone();
                    let _ = swarm
                        .behaviour_mut()
                        .ledger
                        .send_request(&relay, LedgerRequest::ClaimCatalogImport { books });
                    let book_ids: Vec<String> = report
                        .imported_books
                        .iter()
                        .map(|(book_id, _)| book_id.clone())
                        .collect();
                    let _ = swarm
                        .behaviour_mut()
                        .ledger
                        .send_request(&relay, LedgerRequest::RegisterNonCatalogBooks { book_ids });
                    let mut seen_files = HashSet::new();
                    let batches = send_ledger_manifest_registrations(
                        &mut swarm.behaviour_mut().ledger,
                        relay,
                        manifest_dir,
                        &mut seen_files,
                        1,
                    );
                    if batches > 0 {
                        info!("[Ledger] 导入完成，已发送 {} 批 Manifest 自动登记", batches);
                    }
                }
            }
            let manifest_count =
                prepare_local_manifest_providers(manifest_dir, manifest_store, obs.provider_queue);
            info!(
                "[Import] 已排队公告本地 {} 个加密 Manifest，分片将由后台按需公告",
                manifest_count
            );
            if share && !dry_run {
                info!("[Import] 导入完成，开始 Rebalance 分发到网络");
                if let Some(status) = status {
                    if let Ok(mut guard) = status.lock() {
                        guard.task_progress = None;
                    }
                }
                *state = PeerTaskState::Rebalancing(initial_rebalance_run(RebalanceOptions {
                    manifests_dir: manifest_dir.to_path_buf(),
                    dry_run: false,
                    limit: None,
                }));
                return Ok(TaskDrive::Continue);
            }
            Ok(TaskDrive::Finished(Some(format!(
                "导入完成：{}",
                report.summary()
            ))))
        }
        PeerTaskState::Probing(probe) => {
            let boot_ids: HashSet<PeerId> = bootstraps
                .iter()
                .filter_map(|addr| match addr.iter().last() {
                    Some(Protocol::P2p(id)) => Some(id),
                    _ => None,
                })
                .collect();
            let has_connected = swarm.connected_peers().next().is_some();
            if probe.started.elapsed() < probe.wait && !(boot_ids.is_empty() && !has_connected) {
                return Ok(TaskDrive::Continue);
            }
            let local = *swarm.local_peer_id();
            let mut boot_list: Vec<PeerId> = boot_ids.iter().copied().collect();
            boot_list.sort_by_key(|p| p.to_string());
            let bootstraps_json: Vec<serde_json::Value> = boot_list
                .iter()
                .map(|peer| {
                    serde_json::json!({
                        "peer_id": peer.to_string(),
                        "connected": swarm.is_connected(peer),
                        "rtt_ms": obs.rtts.get(peer).map(|d| d.as_millis() as u64),
                    })
                })
                .collect();
            let mut connected: Vec<PeerId> = swarm
                .connected_peers()
                .copied()
                .filter(|p| *p != local)
                .collect();
            connected.sort_by_key(|p| p.to_string());
            let connected_json: Vec<serde_json::Value> = connected
                .iter()
                .map(|peer| {
                    serde_json::json!({
                        "peer_id": peer.to_string(),
                        "is_bootstrap": boot_ids.contains(peer),
                        "rtt_ms": obs.rtts.get(peer).map(|d| d.as_millis() as u64),
                    })
                })
                .collect();
            let output = serde_json::json!({
                "bootstraps": bootstraps_json,
                "connected_peers": connected_json,
            });
            println!(
                "{}",
                serde_json::to_string(&output).unwrap_or_else(|_| "{}".into())
            );
            Ok(TaskDrive::Finished(None))
        }
    }
}

fn initial_rebalance_run(opts: RebalanceOptions) -> RebalanceRun {
    RebalanceRun {
        opts,
        initialized: false,
        jobs: Vec::new(),
        in_flight: HashMap::new(),
        manifest_jobs: Vec::new(),
        manifest_blobs: HashMap::new(),
        manifest_in_flight: HashMap::new(),
        keep_local: HashSet::new(),
        pushed: 0,
        failed: 0,
        freed_bytes: 0,
        wait_logged: None,
        wait_since: None,
    }
}

fn task_to_state(
    task: PeerTask,
    manifest_dir: &Path,
    daemon_status: Option<Arc<Mutex<DaemonStatus>>>,
) -> Result<PeerTaskState> {
    Ok(match task {
        PeerTask::Upload(opts) => PeerTaskState::UploadWait {
            opts,
            started: Instant::now(),
            remaining: Vec::new(),
            results: Vec::new(),
        },
        PeerTask::UploadBatch(mut items) => {
            if items.is_empty() {
                bail!("批量上传列表为空");
            }
            let first = items.remove(0);
            PeerTaskState::UploadWait {
                opts: first,
                started: Instant::now(),
                remaining: items,
                results: Vec::new(),
            }
        }
        PeerTask::Import(opts) => {
            if !opts.import.path.exists() {
                bail!("导入路径不存在: {}", opts.import.path.display());
            }
            PeerTaskState::Importing {
                opts,
                status: daemon_status,
            }
        }
        PeerTask::DownloadByMd5(opts) => {
            let md5 = normalize_md5(&opts.md5)?;
            let lookup_key = lookup_key_hex_for_md5(&md5)?;
            if let Some(envelope) = find_local_manifest_by_md5(manifest_dir, &md5) {
                info!(
                    "[Manifest] 本地 manifest 命中 md5={} book_id={}",
                    md5, envelope.core.book_id
                );
                PeerTaskState::Downloading(download_run_from_envelope(
                    opts.output,
                    envelope,
                    Some(md5),
                )?)
            } else {
                info!(
                    "[Manifest] 本地未找到 md5={}，开始网络解析 lookup_key={}",
                    md5,
                    short_id(&lookup_key)
                );
                PeerTaskState::ResolvingManifest(ManifestResolveRun {
                    opts: DownloadByMd5Options {
                        md5,
                        output: opts.output,
                    },
                    lookup_key,
                    started: Instant::now(),
                    last_provider_query: None,
                    provider_queries: HashSet::new(),
                    providers: HashSet::new(),
                    last_requested: HashMap::new(),
                    in_flight: HashMap::new(),
                    bad_peers: HashSet::new(),
                    resolved: None,
                    wait_logged: false,
                })
            }
        }
        PeerTask::Download(opts) => {
            let json = fs::read_to_string(&opts.manifest)
                .with_context(|| format!("读取 manifest 文件失败: {}", opts.manifest.display()))?;
            let ManifestEnvelope {
                manifest_id,
                core: manifest,
                metadata,
            } = ManifestEnvelope::from_json(&json)?;
            info!(
                "[Download] manifest 已校验: book_id={} manifest_id={}",
                manifest.book_id, manifest_id
            );
            let mut pending = HashMap::new();
            let mut seen = HashSet::new();
            for stripe in &manifest.stripes {
                for id in stripe {
                    if seen.insert(id.clone()) {
                        pending.insert(
                            id.clone(),
                            PendingFetch {
                                attempts: 0,
                                in_flight: false,
                                tried: HashSet::new(),
                            },
                        );
                    }
                }
            }
            let total = pending.len();
            PeerTaskState::Downloading(DownloadRun {
                opts,
                manifest_id,
                manifest,
                metadata,
                collected: HashMap::new(),
                pending,
                in_flight: HashMap::new(),
                total,
                initialized: false,
                last_progress: Instant::now(),
                provider_queries: HashMap::new(),
                provider_tried_queries: HashSet::new(),
                known_providers: HashMap::new(),
                expected_md5: None,
                ledger_download_id: None,
                ledger_relay: None,
                pending_buyer_acks: Vec::new(),
                ledger_acks: Vec::new(),
                ledger_open_request: None,
                ledger_open_sent_at: None,
                ledger_open_confirmed: false,
                ledger_failure: None,
                ledger_settled: false,
            })
        }
        PeerTask::Probe(opts) => PeerTaskState::Probing(ProbeRun {
            started: Instant::now(),
            wait: Duration::from_secs(opts.wait_secs.min(60)),
        }),
        PeerTask::Rebalance(opts) => PeerTaskState::Rebalancing(initial_rebalance_run(opts)),
    })
}

fn update_daemon_status(
    status: &Arc<Mutex<DaemonStatus>>,
    local_peer_id: PeerId,
    connected_peers: impl Iterator<Item = (PeerId, bool)>,
    relay_peers: &HashSet<PeerId>,
    peer_rtts: &HashMap<PeerId, Duration>,
    boot_ids: &HashSet<PeerId>,
    task_info: (Option<String>, Option<String>, u64),
) {
    let (current_task, last_result, last_result_seq) = task_info;
    let local = local_peer_id;
    let mut list: Vec<PeerSnapshot> = connected_peers
        .filter(|(p, _)| *p != local)
        .map(|(peer, via_relay)| PeerSnapshot {
            peer_id: peer.to_string(),
            is_relay: relay_peers.contains(&peer),
            is_bootstrap: boot_ids.contains(&peer),
            rtt_ms: peer_rtts.get(&peer).map(|d| d.as_millis() as u64),
            via_relay,
        })
        .collect();
    list.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
    let online_relays = list.iter().filter(|p| p.is_relay).count();
    let online_peers = list.iter().filter(|p| !p.is_relay).count();
    if let Ok(mut guard) = status.lock() {
        let task_progress = guard.task_progress.clone();
        let vault_chunk_count = guard.vault_chunk_count;
        let vault_usage_bytes = guard.vault_usage_bytes;
        *guard = DaemonStatus {
            running: true,
            peer_id: local.to_string(),
            connected_peers: list,
            online_peers,
            online_relays,
            current_task,
            last_result,
            last_result_seq,
            task_progress,
            vault_chunk_count,
            vault_usage_bytes,
        };
    }
}

fn refresh_daemon_vault_stats(status: &Arc<Mutex<DaemonStatus>>, vault: &Vault) {
    let (Ok(chunk_count), Ok(usage_bytes)) = (vault.chunk_count(), vault.usage_bytes()) else {
        return;
    };
    if let Ok(mut guard) = status.lock() {
        guard.vault_chunk_count = Some(chunk_count);
        guard.vault_usage_bytes = Some(usage_bytes);
    }
}

async fn recv_control_task(rx: &mut Option<UnboundedReceiver<PeerTask>>) -> Option<PeerTask> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

pub async fn run_peer_node(
    keypair: Keypair,
    port: u16,
    bootstraps: Vec<Multiaddr>,
    dial_peer: Option<PeerId>,
    vault: Arc<Vault>,
    manifest_paths: ManifestPaths,
    mode: PeerRunMode,
) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
    info!("=== ArcaNet Peer Node ===");
    info!("Local PeerId: {}", local_peer_id);
    let manifest_store = ManifestStore::new(manifest_paths.store_dir);
    let manifest_dir = manifest_paths.manifests_dir;

    let (
        mut control_rx,
        daemon_status,
        mut current_task,
        mut last_result,
        exit_after_task,
        initial_task,
    ) = match mode {
        PeerRunMode::OneShot(task) => {
            let label = task_label(&task);
            (None, None, Some(label), None, true, Some(task))
        }
        PeerRunMode::Daemon(control) => (
            Some(control.task_rx),
            Some(control.status),
            None,
            None,
            false,
            None,
        ),
    };
    let mut task_state: Option<PeerTaskState> = match initial_task {
        Some(task) => Some(task_to_state(task, &manifest_dir, daemon_status.clone())?),
        None => None,
    };
    let mut last_result_seq: u64 = 0;
    if let Some(status) = &daemon_status {
        update_daemon_status(
            status,
            local_peer_id,
            std::iter::empty::<(PeerId, bool)>(),
            &HashSet::new(),
            &HashMap::new(),
            &HashSet::new(),
            (current_task.clone(), last_result.clone(), last_result_seq),
        );
    }

    let ledger_keypair = keypair.clone();
    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_quic()
        .with_dns()?
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|kp, relay_client| {
            let pid = PeerId::from(kp.public());
            let kad_cfg = kad::Config::new(StreamProtocol::new(PROTO_KAD));
            let kademlia =
                kad::Behaviour::with_config(pid, kad::store::MemoryStore::new(pid), kad_cfg);

            PeerBehaviour {
                relay_client,
                dcutr: dcutr::Behaviour::new(pid),
                identify: identify::Behaviour::new(
                    identify::Config::new(PROTO_ID.into(), kp.public())
                        .with_agent_version(peer_agent_version()),
                ),
                ping: ping::Behaviour::new(
                    ping::Config::new().with_interval(Duration::from_secs(15)),
                ),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
                chunk: chunk::chunk_behaviour(),
                ledger: ledger_protocol::ledger_behaviour(),
            }
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    swarm.listen_on(format!("/ip4/0.0.0.0/udp/{}/quic-v1", port).parse()?)?;
    swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{}", port).parse()?)?;
    swarm
        .behaviour_mut()
        .kademlia
        .set_mode(Some(kad::Mode::Server));

    // 注册引导节点到 Kademlia（地址簿），实际拨号/预约交给下面的重试定时器统一管理
    for addr in &bootstraps {
        if let Some(Protocol::P2p(relay_peer_id)) = addr.iter().last() {
            swarm
                .behaviour_mut()
                .kademlia
                .add_address(&relay_peer_id, addr.clone());
        }
    }

    // 中继预约状态：listener_id -> 对应的中继 PeerId；已成功预约的中继集合
    let bootstrap_relays: HashMap<PeerId, Multiaddr> = bootstraps
        .iter()
        .filter_map(|addr| match addr.iter().last() {
            Some(Protocol::P2p(id)) => Some((id, addr.clone())),
            _ => None,
        })
        .collect();
    let mut circuit_listeners: HashMap<libp2p::core::transport::ListenerId, PeerId> =
        HashMap::new();
    let mut reserved_relays: HashSet<PeerId> = HashSet::new();
    let mut peer_rtts: HashMap<PeerId, Duration> = HashMap::new();
    let mut peer_relayed: HashMap<PeerId, bool> = HashMap::new();
    let mut relay_peers: HashSet<PeerId> = HashSet::new();
    let mut peer_addrs: HashMap<PeerId, Multiaddr> = HashMap::new();
    let mut pending_providers: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut vault_provider_feed: Option<VaultProviderFeed> = None;
    let mut provider_queries: HashSet<kad::QueryId> = HashSet::new();
    let mut provider_tick = tokio::time::interval(Duration::from_millis(250));
    let mut provider_backoff_until: Option<Instant> = None;
    let mut announced_existing = false;
    // Peers we have seen (directly, via Identify, or Kademlia) so they can be
    // re-dialed after idle/network disconnects without needing `dial_peer`.
    let mut known_peers: HashMap<PeerId, Option<Multiaddr>> = HashMap::new();
    let mut last_kad_bootstrap: Option<Instant> = None;
    let mut last_peer_redial: HashMap<PeerId, Instant> = HashMap::new();

    // 周期重试（首次 tick 立即触发）：保证拨号失败 / 中继预约丢失后能自动恢复
    let mut retry = tokio::time::interval(NETWORK_RETRY_INTERVAL);
    let mut task_tick = tokio::time::interval(TASK_TICK);
    let mut status_tick = tokio::time::interval(Duration::from_secs(1));
    let mut heartbeat_tick = tokio::time::interval(HEARTBEAT_INTERVAL);
    let mut last_heartbeat_wall = SystemTime::now();
    let mut ledger_tick = tokio::time::interval(Duration::from_secs(15));
    let mut inventory_tick = tokio::time::interval(Duration::from_millis(50));
    let mut ledger_cmd_tick = tokio::time::interval(Duration::from_millis(200));
    let (ledger_cmd_tx, ledger_cmd_rx) = std::sync::mpsc::channel::<LedgerCommand>();
    let _ = LEDGER_COMMAND_TX.set(Mutex::new(ledger_cmd_tx));
    let mut ledger_cmd_pending: HashMap<
        OutboundRequestId,
        std::sync::mpsc::Sender<LedgerResponse>,
    > = HashMap::new();
    let mut ledger_registered = false;
    let ledger_client_enabled = std::env::var("ARCANET_LEDGER_ENABLED")
        .map(|value| value == "1")
        .unwrap_or(false);
    let mut inventory_upload: Option<InventoryUpload> = None;
    let mut last_synced_inventory: Option<(usize, u64)> = None;
    let mut inventory_pending_since: Option<(usize, u64, Instant)> = None;
    let mut inventory_retry_after: Option<Instant> = None;
    let mut inventory_failures: u32 = 0;
    let mut legacy_inventory_mode = false;
    let mut last_legacy_inventory_submit: Option<Instant> = None;
    let mut storage_refresh_request: Option<OutboundRequestId> = None;
    let mut next_storage_refresh: Option<Instant> = None;
    let mut storage_refresh_unsupported = false;
    let mut manifest_reg_seen: HashSet<String> = HashSet::new();
    let boot_ids: HashSet<PeerId> = bootstraps
        .iter()
        .filter_map(|addr| match addr.iter().last() {
            Some(Protocol::P2p(id)) => Some(id),
            _ => None,
        })
        .collect();

    loop {
        tokio::select! {
            event = swarm.select_next_some() => {
                match event {
                    SwarmEvent::NewListenAddr { listener_id, address, .. } => {
                        if address.iter().any(|p| p == Protocol::P2pCircuit) {
                            if let Some(relay_id) = circuit_listeners.get(&listener_id) {
                                reserved_relays.insert(*relay_id);
                            }
                        }
                        info!("Listening on {}", address);
                    }
                    SwarmEvent::ListenerClosed { listener_id, reason, .. } => {
                        if let Some(relay_id) = circuit_listeners.remove(&listener_id) {
                            reserved_relays.remove(&relay_id);
                            warn!("[Relay Listener Closed] relay={} reason={:?}", relay_id, reason);
                        } else {
                            warn!("[Listener Closed] id={:?} reason={:?}", listener_id, reason);
                        }
                    }
                    SwarmEvent::ListenerError { listener_id, error, .. } => {
                        warn!("[Listener Error] id={:?} err={}", listener_id, error);
                    }
                    SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                        warn!("[Outgoing Connection Error] peer={:?} err={}", peer_id, error);
                    }
                    SwarmEvent::IncomingConnectionError { send_back_addr, error, .. } => {
                        warn!("[Incoming Connection Error] from={} err={}", send_back_addr, error);
                    }
                    SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                        let is_relayed = endpoint.is_relayed();
                        peer_relayed.insert(peer_id, is_relayed);
                        info!(
                            "[Connected] Peer={} | Type={} | Addr={}",
                            peer_id,
                            if is_relayed { "RELAY" } else { "DIRECT" },
                            endpoint.get_remote_address()
                        );
                        let remote_addr = endpoint.get_remote_address().clone();
                        peer_addrs.insert(peer_id, remote_addr.clone());
                        if peer_id != local_peer_id {
                            if multiaddr_is_dialable(&remote_addr) {
                                known_peers.insert(peer_id, Some(remote_addr));
                            } else {
                                known_peers.entry(peer_id).or_insert(None);
                            }
                        }
                        // 与中继直连建立后立即申请预约，避免在同一 tick 内 dial + listen_on 的竞态
                        if let Some(relay_addr) = bootstrap_relays.get(&peer_id).cloned() {
                            let pending = circuit_listeners.values().any(|p| *p == peer_id);
                            if !reserved_relays.contains(&peer_id) && !pending {
                                let circuit_addr = relay_addr.with(Protocol::P2pCircuit);
                                info!("Requesting Relay reservation via {}", circuit_addr);
                                match swarm.listen_on(circuit_addr) {
                                    Ok(id) => {
                                        circuit_listeners.insert(id, peer_id);
                                    }
                                    Err(e) => warn!("[Retry] 中继监听失败: {}", e),
                                }
                            }
                        }
                        if !announced_existing && swarm.connected_peers().next().is_some() {
                            let mut feed = VaultProviderFeed::new(&vault);
                            let count = feed.fill(&mut pending_providers, 256);
                            vault_provider_feed = Some(feed);
                            let manifest_count = prepare_local_manifest_providers(
                                &manifest_dir,
                                &manifest_store,
                                &mut pending_providers,
                            );
                            announced_existing = true;
                            if count > 0 || manifest_count > 0 {
                                info!(
                                    "[Provider] 开始按需公告本地分片（首批 {} 个）与 {} 个加密 Manifest（限速发布）",
                                    count, manifest_count
                                );
                            }
                        }
                    }
                    SwarmEvent::ConnectionClosed { peer_id, cause, .. } => {
                        peer_addrs.remove(&peer_id);
                        peer_relayed.remove(&peer_id);
                        if boot_ids.contains(&peer_id) {
                            // Relay restarted or connection dropped: re-register
                            // and resync inventory after reconnect.
                            ledger_registered = false;
                            inventory_upload = None;
                            last_synced_inventory = None;
                            inventory_pending_since = None;
                            inventory_retry_after = None;
                            inventory_failures = 0;
                            legacy_inventory_mode = false;
                            last_legacy_inventory_submit = None;
                            storage_refresh_request = None;
                            next_storage_refresh = None;
                            storage_refresh_unsupported = false;
                        }
                        info!("[Disconnected] Peer={} cause={:?}", peer_id, cause);
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Identify(identify::Event::Received {
                        peer_id,
                        info,
                        ..
                    })) => {
                        if info.agent_version.starts_with("arcanet-relay/") {
                            relay_peers.insert(peer_id);
                        } else {
                            relay_peers.remove(&peer_id);
                        }
                        let remote = peer_addrs.get(&peer_id);
                        let valid_addrs: Vec<Multiaddr> = info
                            .listen_addrs
                            .into_iter()
                            .filter(|addr| allow_listen_addr(remote, addr))
                            .collect();
                        let first_addr = valid_addrs.first().cloned();
                        for addr in valid_addrs {
                            swarm.behaviour_mut().kademlia.add_address(&peer_id, addr);
                        }
                        if !relay_peers.contains(&peer_id) && !boot_ids.contains(&peer_id) {
                            if let Some(addr) = first_addr {
                                known_peers.insert(peer_id, Some(addr));
                            } else {
                                known_peers.entry(peer_id).or_insert(None);
                            }
                        }
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Dcutr(event)) => {
                        // 关键日志：看到 Ok(...) 说明两台 PC 已绕过 VPS 完成 UDP 直连打洞
                        info!("[DCUtR Hole-Punching] {:?}", event);
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Ping(ping::Event { peer, result, .. })) => {
                        match result {
                            Ok(rtt) => {
                                peer_rtts.insert(peer, rtt);
                                info!("[Ping] Peer={} RTT={:?}", peer, rtt);
                            }
                            Err(e) => warn!("[Ping Failed] Peer={} err={:?}", peer, e),
                        }
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Autonat(autonat::Event::StatusChanged {
                        old,
                        new,
                    })) => {
                        info!("[AutoNAT] {:?} -> {:?}", old, new);
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Chunk(event)) => {
                        match event {
                            request_response::Event::Message { peer, message } => match message {
                                request_response::Message::Request { request, channel, .. } => {
                                    let stored_chunk = match &request {
                                        ChunkProtocolRequest::Put { chunk_id, .. } => Some(chunk_id.clone()),
                                        _ => None,
                                    };
                                    let stored_manifest = match &request {
                                        ChunkProtocolRequest::PutManifest { lookup_key, .. } => Some(lookup_key.clone()),
                                        _ => None,
                                    };
                                    let response = handle_chunk_request(&vault, &manifest_store, peer, request);
                                    let stored_ok = matches!(response, ChunkProtocolResponse::Stored { .. });
                                    let manifest_ok = matches!(response, ChunkProtocolResponse::ManifestStored { .. });
                                    if let Err(e) = swarm.behaviour_mut().chunk.send_response(channel, response) {
                                        warn!("[Chunk] 响应发送失败 peer={} err={:?}", peer, response_summary(&e));
                                    }
                                    if stored_ok {
                                        if let Some(chunk_id) = stored_chunk {
                                            pending_providers.push_back(chunk_id);
                                        }
                                    }
                                    if manifest_ok {
                                        if let Some(lookup_key) = stored_manifest {
                                            pending_providers.push_back(lookup_key);
                                        }
                                    }
                                }
                                request_response::Message::Response { request_id, response } => {
                                    handle_chunk_response(&mut task_state, request_id, peer, response);
                                }
                            },
                            request_response::Event::OutboundFailure { peer, request_id, error } => {
                                handle_outbound_failure(&mut task_state, request_id, peer, error);
                            }
                            request_response::Event::InboundFailure { peer, error, .. } => {
                                warn!("[Chunk] 入站请求失败 peer={} err={}", peer, error);
                            }
                            request_response::Event::ResponseSent { .. } => {}
                        }
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Kademlia(
                        kad::Event::RoutingUpdated { peer, .. },
                    )) => {
                        known_peers.entry(peer).or_insert(None);
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Kademlia(
                        kad::Event::OutboundQueryProgressed { id, result, .. },
                    )) => {
                            provider_queries.remove(&id);
                            let chunk_id = match task_state.as_mut() {
                                Some(PeerTaskState::Downloading(dl)) => {
                                    dl.provider_queries.get(&id).cloned()
                                }
                                _ => None,
                            };
                            if let Some(chunk_id) = chunk_id {
                                match result {
                                    kad::QueryResult::GetProviders(Ok(
                                        kad::GetProvidersOk::FoundProviders { providers, .. },
                                    )) => {
                                        let providers: Vec<PeerId> = providers.into_iter().collect();
                                        info!(
                                            "[Download] 分片 {} 找到 {} 个 provider",
                                            short_id(&chunk_id),
                                            providers.len()
                                        );
                                        for peer in &providers {
                                            if !swarm.is_connected(peer) {
                                                let opts = DialOpts::peer_id(*peer)
                                                    .addresses(Vec::new())
                                                    .extend_addresses_through_behaviour()
                                                    .build();
                                                if let Err(e) = swarm.dial(opts) {
                                                    warn!(
                                                        "[Download] 拨号 provider {} 失败: {}",
                                                        peer, e
                                                    );
                                                }
                                            }
                                        }
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if let Some(p) = dl.pending.get_mut(&chunk_id) {
                                                for peer in &providers {
                                                    p.tried.remove(peer);
                                                }
                                            }
                                            dl.known_providers
                                                .entry(chunk_id)
                                                .or_default()
                                                .extend(providers);
                                        }
                                    }
                                    kad::QueryResult::GetProviders(Ok(
                                        kad::GetProvidersOk::FinishedWithNoAdditionalRecord { .. },
                                    )) => {
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            dl.provider_queries.remove(&id);
                                        }
                                        info!(
                                            "[Download] 分片 {} provider 查询结束",
                                            short_id(&chunk_id)
                                        );
                                    }
                                    kad::QueryResult::GetProviders(Err(err)) => {
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            dl.provider_queries.remove(&id);
                                        }
                                        warn!(
                                            "[Download] 分片 {} provider 查询失败: {}",
                                            short_id(&chunk_id),
                                            err
                                        );
                                    }
                                    _ => {}
                                }
                            } else {
                                let manifest_lookup_key = match task_state.as_mut() {
                                    Some(PeerTaskState::ResolvingManifest(mr))
                                        if mr.provider_queries.contains(&id) =>
                                    {
                                        Some(mr.lookup_key.clone())
                                    }
                                    _ => None,
                                };
                                if let Some(lookup_key) = manifest_lookup_key {
                                    match result {
                                        kad::QueryResult::GetProviders(Ok(
                                            kad::GetProvidersOk::FoundProviders { providers, .. },
                                        )) => {
                                            let providers: Vec<PeerId> = providers.into_iter().collect();
                                            info!(
                                                "[Manifest] {} 找到 {} 个 provider",
                                                short_id(&lookup_key),
                                                providers.len()
                                            );
                                            for peer in &providers {
                                                if !swarm.is_connected(peer) {
                                                    let opts = DialOpts::peer_id(*peer)
                                                        .addresses(Vec::new())
                                                        .extend_addresses_through_behaviour()
                                                        .build();
                                                    if let Err(e) = swarm.dial(opts) {
                                                        warn!(
                                                            "[Manifest] 拨号 provider {} 失败: {}",
                                                            peer, e
                                                        );
                                                    }
                                                }
                                            }
                                            if let Some(PeerTaskState::ResolvingManifest(mr)) =
                                                task_state.as_mut()
                                            {
                                                for peer in providers {
                                                    mr.providers.insert(peer);
                                                }
                                            }
                                        }
                                        kad::QueryResult::GetProviders(Ok(
                                            kad::GetProvidersOk::FinishedWithNoAdditionalRecord { .. },
                                        )) => {
                                            if let Some(PeerTaskState::ResolvingManifest(mr)) =
                                                task_state.as_mut()
                                            {
                                                mr.provider_queries.remove(&id);
                                            }
                                            info!(
                                                "[Manifest] {} provider 查询结束",
                                                short_id(&lookup_key)
                                            );
                                        }
                                        kad::QueryResult::GetProviders(Err(err)) => {
                                            if let Some(PeerTaskState::ResolvingManifest(mr)) =
                                                task_state.as_mut()
                                            {
                                                mr.provider_queries.remove(&id);
                                            }
                                            warn!(
                                                "[Manifest] {} provider 查询失败: {}",
                                                short_id(&lookup_key),
                                                err
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Ledger(event)) => match event {
                        request_response::Event::Message {
                            peer,
                            message: request_response::Message::Request { channel, .. },
                        } => {
                            warn!(
                                "[Ledger] 普通 peer 不处理账本请求，请连接 relay；peer={}",
                                peer
                            );
                            let _ = swarm.behaviour_mut().ledger.send_response(
                                channel,
                                LedgerResponse::Error {
                                    message: "ledger requests must be sent to a relay".into(),
                                },
                            );
                        }
                        request_response::Event::Message {
                            peer,
                            message:
                                request_response::Message::Response {
                                    request_id,
                                    response,
                                },
                        } => {
                            if inventory_upload
                                .as_ref()
                                .is_some_and(|upload| upload.in_flight == Some(request_id))
                            {
                                let mut success_final = false;
                                let mut abort = false;
                                if let Some(upload) = inventory_upload.as_mut() {
                                    upload.in_flight = None;
                                    match &response {
                                        LedgerResponse::Ok { .. }
                                        | LedgerResponse::StorageChallenge { .. } => {
                                            if upload.awaiting_final {
                                                success_final = true;
                                            }
                                        }
                                        _ => abort = true,
                                    }
                                }
                                if success_final {
                                    if let Some(upload) = inventory_upload.take() {
                                        info!(
                                            "[Ledger] 分片库存同步完成：chunks={} batches={} elapsed={:.1}s",
                                            upload.sent_chunks,
                                            upload.sent_batches,
                                            upload.started.elapsed().as_secs_f64()
                                        );
                                        last_synced_inventory = Some(upload.vault_stats);
                                        next_storage_refresh =
                                            Some(Instant::now() + Duration::from_secs(1800));
                                    }
                                    inventory_pending_since = None;
                                    inventory_retry_after = None;
                                    inventory_failures = 0;
                                } else if abort {
                                    if let Some(upload) = inventory_upload.take() {
                                        warn!(
                                            "[Ledger] 分片库存上传中止：chunks={} batches={} response={:?}",
                                            upload.sent_chunks, upload.sent_batches, response
                                        );
                                    }
                                    inventory_failures = inventory_failures.saturating_add(1);
                                    let backoff = if inventory_failures >= 2 { 3600 } else { 10 };
                                    inventory_retry_after =
                                        Some(Instant::now() + Duration::from_secs(backoff));
                                }
                            }
                            if storage_refresh_request == Some(request_id) {
                                storage_refresh_request = None;
                            }
                            if let Some(reply) = ledger_cmd_pending.remove(&request_id) {
                                let _ = reply.send(response);
                            } else {
                                match response {
                                    LedgerResponse::StorageChallenge {
                                        challenge_id,
                                        chunk_id,
                                        ..
                                    } => match vault.get_chunk(&chunk_id) {
                                        Ok(Some(data)) => {
                                            let _ = swarm.behaviour_mut().ledger.send_request(
                                                &peer,
                                                LedgerRequest::SubmitStorageProof {
                                                    challenge_id,
                                                    chunk_id,
                                                    data,
                                                    proof_mode: "chunk".into(),
                                                    subchunk_merkle: Vec::new(),
                                                },
                                            );
                                        }
                                        Ok(None) => warn!(
                                            "[Ledger] 存储挑战应答失败：本地缺少分片 {}",
                                            short_id(&chunk_id)
                                        ),
                                        Err(e) => warn!(
                                            "[Ledger] 存储挑战应答失败：读取分片 {} 出错: {}",
                                            short_id(&chunk_id),
                                            e
                                        ),
                                    },
                                    LedgerResponse::StorageAccepted {
                                        weight_bytes,
                                        valid_until_hour,
                                    } => {
                                        next_storage_refresh =
                                            Some(Instant::now() + Duration::from_secs(1800));
                                        info!(
                                            "[Ledger] 存储挑战通过：weight_bytes={} valid_until_hour={}",
                                            weight_bytes, valid_until_hour
                                        );
                                    }
                                    LedgerResponse::Ok { message } => {
                                        if message.contains("no storage inventory") {
                                            debug!("[Ledger] 存储挑战续期跳过: {message}");
                                        }
                                    }
                                    LedgerResponse::DownloadOpened { download_id, .. } => {
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if dl.ledger_download_id.as_deref()
                                                == Some(download_id.as_str())
                                            {
                                                dl.ledger_open_confirmed = true;
                                                dl.ledger_open_request = None;
                                            }
                                        }
                                    }
                                    LedgerResponse::Error { message } => {
                                        if message.contains("register first") {
                                            ledger_registered = false;
                                        }
                                        if message.contains("storage proof failed") {
                                            warn!("[Ledger] 存储挑战应答失败：relay 校验未通过");
                                        }
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if dl.ledger_open_request == Some(request_id) {
                                                dl.ledger_failure = Some(message);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        request_response::Event::OutboundFailure {
                            peer,
                            request_id,
                            error,
                        } => {
                            warn!("[Ledger] 出站请求失败 peer={} err={}", peer, error);
                            if storage_refresh_request == Some(request_id) {
                                storage_refresh_request = None;
                                let error_text = error.to_string();
                                if inventory_protocol_incompatible(&error_text) {
                                    storage_refresh_unsupported = true;
                                    next_storage_refresh = None;
                                    warn!(
                                        "[Ledger] 当前 relay 不支持存储挑战续期（旧版本）；升级 relay 后会自动恢复周期续期"
                                    );
                                } else {
                                    next_storage_refresh =
                                        Some(Instant::now() + Duration::from_secs(60));
                                }
                            }
                            if inventory_upload
                                .as_ref()
                                .is_some_and(|upload| upload.in_flight == Some(request_id))
                            {
                                if let Some(upload) = inventory_upload.take() {
                                    warn!(
                                        "[Ledger] 分片库存上传因请求失败中止：chunks={} batches={}",
                                        upload.sent_chunks, upload.sent_batches
                                    );
                                }
                                let error_text = error.to_string();
                                if inventory_protocol_incompatible(&error_text) {
                                    legacy_inventory_mode = true;
                                    inventory_retry_after = None;
                                    last_legacy_inventory_submit = None;
                                    warn!(
                                        "[Ledger] 当前 relay 不支持流式库存协议（可能仍是旧版本）；已回退旧版库存上报，升级并重启 relay 后会自动恢复完整库存统计"
                                    );
                                } else {
                                    inventory_failures = inventory_failures.saturating_add(1);
                                    let backoff =
                                        if inventory_failures >= 2 { 3600 } else { 10 };
                                    inventory_retry_after =
                                        Some(Instant::now() + Duration::from_secs(backoff));
                                }
                            }
                            if let Some(PeerTaskState::Downloading(dl)) = task_state.as_mut() {
                                if dl.ledger_open_request == Some(request_id) {
                                    dl.ledger_failure =
                                        Some(format!("托管请求发送失败: {error}"));
                                }
                            }
                        }
                        request_response::Event::InboundFailure { peer, error, .. } => {
                            warn!("[Ledger] 入站请求失败 peer={} err={}", peer, error);
                        }
                        _ => {}
                    }
                    _ => {}
                }
            }
            _ = provider_tick.tick() => {
                // Keep queued announcements until at least one peer/relay is connected,
                // otherwise start_providing has nobody to publish to (e.g. solo local import).
                let connected = swarm.connected_peers().next().is_some();
                let backed_off = provider_backoff_until.is_some_and(|until| Instant::now() < until);
                if connected && !backed_off && pending_providers.len() < 64 {
                    if let Some(feed) = vault_provider_feed.as_mut() {
                        feed.fill(&mut pending_providers, 64);
                    }
                }
                let mut slots = if connected && !backed_off {
                    8usize.saturating_sub(provider_queries.len())
                } else {
                    0
                };
                while slots > 0 {
                    let Some(key) = pending_providers.pop_front() else {
                        break;
                    };
                    match swarm
                        .behaviour_mut()
                        .kademlia
                        .start_providing(kad::RecordKey::new(&key.as_bytes()))
                    {
                        Ok(query_id) => {
                            provider_queries.insert(query_id);
                            slots -= 1;
                        }
                        Err(e) => {
                            warn!(
                                "[Provider] 公告 {} 失败，暂停 60 秒: {}",
                                short_id(&key),
                                e
                            );
                            provider_backoff_until =
                                Some(Instant::now() + Duration::from_secs(60));
                            break;
                        }
                    }
                }
            }
            _ = retry.tick() => {
                for addr in &bootstraps {
                    let Some(Protocol::P2p(relay_id)) = addr.iter().last() else {
                        continue;
                    };
                    // 1) 未连接则重新拨号；预约留到连接建立后由 ConnectionEstablished 触发
                    if !swarm.is_connected(&relay_id) {
                        warn!("[Retry] 未连接到中继 {}，重新拨号 {}", relay_id, addr);
                        if let Err(e) = swarm.dial(addr.clone()) {
                            warn!("[Retry] 拨号 {} 失败: {}", addr, e);
                        }
                        continue;
                    }
                    // 2) 未预约中继（且没有正在申请中的监听）则重新申请
                    let pending = circuit_listeners.values().any(|p| *p == relay_id);
                    if !reserved_relays.contains(&relay_id) && !pending {
                        let circuit_addr = addr.clone().with(Protocol::P2pCircuit);
                        info!("Requesting Relay reservation via {}", circuit_addr);
                        match swarm.listen_on(circuit_addr) {
                            Ok(id) => {
                                circuit_listeners.insert(id, relay_id);
                            }
                            Err(e) => warn!("[Retry] 中继监听失败: {}", e),
                        }
                    }
                }

                // 3) --dial-peer：目标尚未连接且首个中继已预约，则经中继重新拨号（会触发 DCUtR）
                if let (Some(target_peer), Some(first_relay)) = (dial_peer, bootstraps.first()) {
                    if !swarm.is_connected(&target_peer) {
                        if let Some(Protocol::P2p(relay_id)) = first_relay.iter().last() {
                            if reserved_relays.contains(&relay_id) {
                                let target_via_relay = first_relay
                                    .clone()
                                    .with(Protocol::P2pCircuit)
                                    .with(Protocol::P2p(target_peer));
                                info!("Dialing target peer via relay: {}", target_via_relay);
                                if let Err(e) = swarm.dial(target_via_relay) {
                                    warn!("[Retry] 经中继拨号 {} 失败: {}", target_peer, e);
                                }
                            }
                        }
                    }
                }

                // 4) 周期发现/重连：避免 provider 公告结束后连接空闲关闭、
                // 普通 peer 从网络中“消失”。通过中继定期 bootstrap Kademlia，
                // 并重连已认识的普通 peer。
                let relay_connected = boot_ids.iter().any(|id| swarm.is_connected(id));
                if relay_connected {
                    if last_kad_bootstrap
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                    {
                        last_kad_bootstrap = Some(Instant::now());
                        match swarm.behaviour_mut().kademlia.bootstrap() {
                            Ok(_) => info!("[Discovery] 触发 Kademlia bootstrap"),
                            Err(e) => warn!("[Discovery] Kademlia bootstrap 跳过: {}", e),
                        }
                    }

                    let now = Instant::now();
                    let local = *swarm.local_peer_id();
                    let to_redial: Vec<(PeerId, Option<Multiaddr>)> = known_peers
                        .iter()
                        .filter(|(peer, _)| {
                            **peer != local
                                && !relay_peers.contains(*peer)
                                && !boot_ids.contains(*peer)
                                && !swarm.is_connected(peer)
                                && last_peer_redial
                                    .get(peer)
                                    .is_none_or(|t| now.duration_since(*t) >= Duration::from_secs(30))
                        })
                        .map(|(peer, addr)| (*peer, addr.clone()))
                        .collect();
                    for (peer, addr) in to_redial {
                        last_peer_redial.insert(peer, now);
                        info!("[Retry] 重新连接已知 peer {}", peer);
                        let addresses: Vec<Multiaddr> = addr.into_iter().collect();
                        let opts = DialOpts::peer_id(peer)
                            .addresses(addresses)
                            .extend_addresses_through_behaviour()
                            .build();
                        if let Err(e) = swarm.dial(opts) {
                            warn!("[Retry] 重新拨号 {} 失败: {}", peer, e);
                        }
                    }
                }
            }
            task = recv_control_task(&mut control_rx), if task_state.is_none() => {
                if let Some(task) = task {
                    let label = task_label(&task);
                    match task_to_state(task, &manifest_dir, daemon_status.clone()) {
                        Ok(state) => {
                            task_state = Some(state);
                            current_task = Some(label.clone());
                            last_result = None;
                            info!("[Daemon] 接受到任务: {label}");
                        }
                        Err(e) => {
                            error!("[Daemon] 任务启动失败: {:#}", e);
                            current_task = None;
                            last_result = Some(format!("任务启动失败: {e:#}"));
                            last_result_seq += 1;
                        }
                    }
                    if let Some(status) = &daemon_status {
                        if let Ok(mut guard) = status.lock() {
                            guard.task_progress = None;
                        }
                        update_daemon_status(
                            status,
                            local_peer_id,
                            swarm.connected_peers().map(|p| (*p, peer_relayed.get(p).copied().unwrap_or(false))),
                            &relay_peers,
                            &peer_rtts,
                            &boot_ids,
                            (current_task.clone(), last_result.clone(), last_result_seq),
                        );
                    }
                }
            }
            _ = ledger_cmd_tick.tick() => {
                while let Ok(command) = ledger_cmd_rx.try_recv() {
                    if !ledger_client_enabled {
                        let _ = command.reply.send(LedgerResponse::Error {
                            message: "ledger is disabled on this node".into(),
                        });
                        continue;
                    }
                    let relay = boot_ids
                        .iter()
                        .find(|id| **id != local_peer_id && swarm.is_connected(id))
                        .copied();
                    if let Some(relay) = relay {
                        let request_id = swarm
                            .behaviour_mut()
                            .ledger
                            .send_request(&relay, command.request);
                        ledger_cmd_pending.insert(request_id, command.reply);
                    } else {
                        let _ = command.reply.send(LedgerResponse::Error {
                            message: "relay not connected".into(),
                        });
                    }
                }
            }
            _ = ledger_tick.tick() => {
                if ledger_client_enabled {
                    let relay = boot_ids
                        .iter()
                        .find(|id| **id != local_peer_id && swarm.is_connected(id))
                        .copied();
                    if let Some(relay) = relay {
                        let mut registered_now = false;
                        if !ledger_registered {
                            let _ = swarm
                                .behaviour_mut()
                                .ledger
                                .send_request(&relay, LedgerRequest::Register);
                            ledger_registered = true;
                            registered_now = true;
                        }
                        if !registered_now {
                            let _ = swarm
                                .behaviour_mut()
                                .ledger
                                .send_request(&relay, LedgerRequest::Heartbeat);
                            let now = Instant::now();
                            let retry_ready =
                                inventory_retry_after.is_none_or(|until| now >= until);
                            // Inventory is O(1) to check via Vault stats. Only
                            // scan/upload when the vault changed (or after a
                            // reconnect/relay restart), debounced until stable
                            // and no import/upload task is running.
                            if legacy_inventory_mode {
                                if last_legacy_inventory_submit
                                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(3600))
                                {
                                    let entries =
                                        collect_legacy_ledger_inventory(&manifest_dir, &vault);
                                    if !entries.is_empty() {
                                        let _ = swarm.behaviour_mut().ledger.send_request(
                                            &relay,
                                            LedgerRequest::SubmitInventory { entries },
                                        );
                                    }
                                    last_legacy_inventory_submit = Some(now);
                                }
                            } else if inventory_upload.is_none() && retry_ready {
                                let current_stats = (
                                    vault.chunk_count().unwrap_or(0),
                                    vault.usage_bytes().unwrap_or(0),
                                );
                                if last_synced_inventory == Some(current_stats) {
                                    inventory_pending_since = None;
                                } else if current_task.is_none() {
                                    match inventory_pending_since {
                                        Some((count, usage, since))
                                            if (count, usage) == current_stats
                                                && since.elapsed() >= Duration::from_secs(5) =>
                                        {
                                            inventory_pending_since = None;
                                            inventory_upload = Some(InventoryUpload::new(
                                                &vault,
                                                current_stats,
                                            ));
                                            info!(
                                                "[Ledger] 本地分片库存变化，开始流式重新上报（chunks={} bytes={}）",
                                                current_stats.0, current_stats.1
                                            );
                                        }
                                        Some((count, usage, _))
                                            if (count, usage) == current_stats => {}
                                        _ => {
                                            inventory_pending_since =
                                                Some((current_stats.0, current_stats.1, now));
                                        }
                                    }
                                }
                            }
                            let batches = send_ledger_manifest_registrations(
                                &mut swarm.behaviour_mut().ledger,
                                relay,
                                &manifest_dir,
                                &mut manifest_reg_seen,
                                4,
                            );
                            if batches > 0 {
                                info!(
                                    "[Ledger] 已发送 {} 批 Manifest 自动登记（累计 {} 个文件）",
                                    batches,
                                    manifest_reg_seen.len()
                                );
                            }
                            // Storage proofs expire; renew with one random
                            // chunk from the relay's cached inventory instead
                            // of rescanning/re-uploading the full vault.
                            if !legacy_inventory_mode
                                && !storage_refresh_unsupported
                                && inventory_upload.is_none()
                                && storage_refresh_request.is_none()
                                && last_synced_inventory.is_some()
                                && next_storage_refresh.is_none_or(|due| now >= due)
                            {
                                let request_id = swarm.behaviour_mut().ledger.send_request(
                                    &relay,
                                    LedgerRequest::RequestStorageChallenge,
                                );
                                storage_refresh_request = Some(request_id);
                                next_storage_refresh =
                                    Some(now + Duration::from_secs(1800));
                                debug!("[Ledger] 发送存储挑战续期请求");
                            }
                        }
                    } else {
                        ledger_registered = false;
                    }
                }
            }
            _ = inventory_tick.tick() => {
                if ledger_client_enabled
                    && inventory_upload
                        .as_ref()
                        .is_some_and(|upload| upload.in_flight.is_none())
                {
                    let relay = boot_ids
                        .iter()
                        .find(|id| **id != local_peer_id && swarm.is_connected(id))
                        .copied();
                    if let Some(relay) = relay {
                        if let Some(upload) = inventory_upload.as_mut() {
                            let (data, done) = upload.build_batch();
                            let seq = upload.next_seq;
                            upload.next_seq += 1;
                            upload.awaiting_final = done;
                            let request_id = swarm.behaviour_mut().ledger.send_request(
                                &relay,
                                LedgerRequest::InventoryBatch {
                                    sync_id: upload.sync_id,
                                    seq,
                                    data,
                                    done,
                                },
                            );
                            upload.in_flight = Some(request_id);
                            if seq % 20 == 0 || done {
                                info!(
                                    "[Ledger] 分片库存上传中：batch={} sent_chunks={} done={}",
                                    seq, upload.sent_chunks, done
                                );
                            }
                        }
                    }
                }
            }
            _ = heartbeat_tick.tick() => {
                let now = SystemTime::now();
                if let Some(gap) = sleep_wake_gap(last_heartbeat_wall, now) {
                    warn!(
                        "[Heartbeat] 检测到休眠/时间跳跃 {:.1}s，重新连接引导节点并刷新 Relay 预约",
                        gap.as_secs_f64()
                    );
                    // Drop stale circuit listeners/reservations and reconnect relays.
                    let listeners: Vec<_> = circuit_listeners.drain().map(|(id, _)| id).collect();
                    for listener_id in listeners {
                        swarm.remove_listener(listener_id);
                    }
                    reserved_relays.clear();
                    last_kad_bootstrap = None;
                    last_peer_redial.clear();
                    let relay_ids: Vec<PeerId> = boot_ids.iter().copied().collect();
                    for relay_id in relay_ids {
                        if swarm.is_connected(&relay_id) {
                            let _ = swarm.disconnect_peer_id(relay_id);
                        }
                    }
                    for addr in &bootstraps {
                        if let Err(e) = swarm.dial(addr.clone()) {
                            warn!("[Heartbeat] 重连 {} 失败: {}", addr, e);
                        }
                    }
                    match swarm.behaviour_mut().kademlia.bootstrap() {
                        Ok(_) => info!("[Heartbeat] 已触发 Kademlia bootstrap"),
                        Err(e) => warn!("[Heartbeat] Kademlia bootstrap 跳过: {}", e),
                    }
                }
                // Also runs for clock rollback (`Err`): only reset the baseline.
                last_heartbeat_wall = now;
            }
            _ = status_tick.tick() => {
                if let Some(status) = &daemon_status {
                    update_daemon_status(
                        status,
                        local_peer_id,
                        swarm.connected_peers().map(|p| (*p, peer_relayed.get(p).copied().unwrap_or(false))),
                        &relay_peers,
                        &peer_rtts,
                        &boot_ids,
                        (current_task.clone(), last_result.clone(), last_result_seq),
                    );
                    refresh_daemon_vault_stats(status, &vault);
                }
            }
            _ = task_tick.tick(), if task_state.is_some() => {
                if let Some(state) = task_state.as_mut() {
                    let mut observations = PeerObservations {
                        rtts: &peer_rtts,
                        relays: &relay_peers,
                        provider_queue: &mut pending_providers,
                        ledger_keypair: Some(&ledger_keypair),
                    };
                    let outcome = drive_task(
                        &mut swarm,
                        &vault,
                        &manifest_store,
                        &manifest_dir,
                        state,
                        &bootstraps,
                        &mut observations,
                    );
                    match outcome {
                        Ok(TaskDrive::Continue) => {}
                        Ok(TaskDrive::Finished(result)) => {
                            let result_text = result.unwrap_or_else(|| "任务完成".into());
                            task_state = None;
                            if exit_after_task {
                                return Ok(());
                            }
                            info!("[Daemon] 任务完成: {result_text}");
                            current_task = None;
                            last_result = Some(result_text);
                            last_result_seq += 1;
                            if let Some(status) = &daemon_status {
                                if let Ok(mut guard) = status.lock() {
                                    guard.task_progress = None;
                                }
                                update_daemon_status(
                                    status,
                                    local_peer_id,
                                    swarm.connected_peers().map(|p| (*p, peer_relayed.get(p).copied().unwrap_or(false))),
                                    &relay_peers,
                                    &peer_rtts,
                                    &boot_ids,
                                    (current_task.clone(), last_result.clone(), last_result_seq),
                                );
                            }
                        }
                        Err(e) => {
                            let failure_message = upload_failure_from_state(state, &e)
                                .unwrap_or_else(|| format!("任务失败: {e:#}"));
                            task_state = None;
                            error!("[Task] 任务失败: {:#}", e);
                            if exit_after_task {
                                return Err(e);
                            }
                            current_task = None;
                            last_result = Some(failure_message);
                            last_result_seq += 1;
                            if let Some(status) = &daemon_status {
                                if let Ok(mut guard) = status.lock() {
                                    guard.task_progress = None;
                                }
                                update_daemon_status(
                                    status,
                                    local_peer_id,
                                    swarm.connected_peers().map(|p| (*p, peer_relayed.get(p).copied().unwrap_or(false))),
                                    &relay_peers,
                                    &peer_rtts,
                                    &boot_ids,
                                    (current_task.clone(), last_result.clone(), last_result_seq),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod ledger_handler_tests {
    use super::*;

    #[test]
    fn relay_ledger_register_faucet_heartbeat_and_persist() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-p2p-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 5).unwrap();
        let mut challenges = HashMap::new();

        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Heartbeat,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::QueryAccount,
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Account {
                registered,
                balance_units,
                online_minutes,
                faucet_claimed,
                ..
            } => {
                assert!(registered);
                assert_eq!(balance_units, arcanet_ledger::UNITS_PER_ARC);
                assert!(online_minutes > 0);
                assert!(faucet_claimed);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        let loaded = arcanet_ledger::LedgerEngine::load(&path).unwrap().unwrap();
        assert_eq!(
            loaded.ledger.balance(&peer.to_string()),
            arcanet_ledger::UNITS_PER_ARC
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_inventory_batches_report_full_weight_and_challenge() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!(
            "arcanet-ledger-stream-inventory-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 9).unwrap();
        let mut challenges = HashMap::new();
        let proof_data = b"streamed inventory chunk payload".to_vec();
        let chunk_id = blake3::hash(&proof_data).to_hex().to_string();
        let chunk_bytes = arcanet_ledger::decode_chunk_id_bytes(&chunk_id).unwrap();
        let mut manifest = arcanet_ledger::LegalManifest::default();
        manifest.chunks.insert(chunk_id.clone(), 262_144);
        // Register after the account so the relay accepts inventory batches.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        engine.register_manifest("manifest-stream", manifest);

        let mut payload = Vec::new();
        payload.extend_from_slice(&chunk_bytes);
        payload.extend_from_slice(&[0xAB; 32]); // non-whitelisted chunk
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::InventoryBatch {
                sync_id: 7,
                seq: 0,
                data: payload.clone(),
                done: false,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        // Duplicate the same chunk in the final batch: weight must not double.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::InventoryBatch {
                sync_id: 7,
                seq: 1,
                data: payload,
                done: true,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data: proof_data.clone(),
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, 262_144);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let peer_id = peer.to_string();
        assert_eq!(engine.compact_inventory_chunk_count(&peer_id), 1);

        // Refresh requests reuse the cached inventory and issue a fresh
        // one-chunk challenge without another inventory upload.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::RequestStorageChallenge,
            &mut engine,
            &mut challenges,
            &path,
        );
        let (refresh_challenge, refresh_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected refresh response: {other:?}"),
        };
        assert_eq!(refresh_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id: refresh_challenge,
                chunk_id: refresh_chunk,
                data: proof_data,
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::StorageAccepted { .. }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_inventory_challenge_and_proof_roundtrip() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let peer_id = peer.to_string();
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-storage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 6).unwrap();
        let data = b"verified chunk payload".to_vec();
        let chunk_id = blake3::hash(&data).to_hex().to_string();
        let mut manifest = arcanet_ledger::LegalManifest::default();
        manifest.chunks.insert(chunk_id.clone(), data.len() as u64);
        manifest
            .allowed_holders
            .insert(chunk_id.clone(), vec![peer_id.clone()]);
        engine.register_manifest("manifest-1", manifest);
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![arcanet_ledger::InventoryEntry {
                    manifest_id: "manifest-1".into(),
                    chunk_id: chunk_id.clone(),
                    bytes: data.len() as u64,
                }],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected challenge: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data: data.clone(),
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, data.len() as u64);
            }
            other => panic!("unexpected proof response: {other:?}"),
        }
        assert!(engine.storage_valid_until_hour.contains_key(&peer_id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_escrow_ack_and_settlement_roundtrip() {
        let buyer_key = Keypair::generate_ed25519();
        let buyer = PeerId::from(buyer_key.public());
        let provider = PeerId::from(Keypair::generate_ed25519().public());
        let peer1 = PeerId::from(Keypair::generate_ed25519().public());
        let relay1 = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-dl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 8).unwrap();
        let mut challenges = HashMap::new();
        // Relays are operator-registered roles; clients cannot self-claim relay status.
        engine.register_account(&relay1.to_string(), true, 0);
        for peer in [&buyer, &provider, &peer1, &relay1] {
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Heartbeat,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            buyer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let download_id = match handle_ledger_request(
            buyer,
            LedgerRequest::OpenDownload {
                book_size: 1000,
                download_id: "dl-test".into(),
                book_id: None,
            },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::DownloadOpened {
                download_id,
                price_units,
            } => {
                assert_eq!(price_units, arcanet_ledger::UNITS_PER_ARC);
                download_id
            }
            other => panic!("unexpected open response: {other:?}"),
        };
        let buyer_id = buyer.to_string();
        let provider_id = provider.to_string();
        let signature = buyer_key
            .sign(&ledger_protocol::buyer_ack_payload(
                &download_id,
                &buyer_id,
                "c1",
                &provider_id,
                500,
            ))
            .unwrap();
        let ack = arcanet_ledger::BuyerChunkAck {
            download_id: download_id.clone(),
            buyer: buyer_id,
            chunk_id: "c1".into(),
            provider_id,
            bytes: 500,
            buyer_signature: signature,
        };
        let resp = handle_ledger_request(
            provider,
            LedgerRequest::SubmitBuyerAck(ack.clone()),
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            buyer,
            LedgerRequest::SettleDownload {
                download_id,
                acks: vec![ack],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Settlement(outcome) => {
                assert_eq!(
                    outcome.provider_payouts.get(&provider.to_string()),
                    Some(&50_000_000)
                );
                assert_eq!(outcome.burned_units, 30_000_000);
            }
            other => panic!("unexpected settlement: {other:?}"),
        }
        // A provider may additionally win the 15% random online-peer share.
        assert!(engine.ledger.balance(&provider.to_string()) >= 50_000_000);
        assert!(engine.ledger.is_conserved());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paid_download_with_book_id_unlocks_non_catalog_demand_reward() {
        let importer = PeerId::from(Keypair::generate_ed25519().public());
        let buyer_a_key = Keypair::generate_ed25519();
        let buyer_b_key = Keypair::generate_ed25519();
        let buyer_a = PeerId::from(buyer_a_key.public());
        let buyer_b = PeerId::from(buyer_b_key.public());
        let provider = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-demand-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 12).unwrap();
        let mut challenges = HashMap::new();
        for peer in [importer, buyer_a, buyer_b, provider] {
            let _ = handle_ledger_request(
                peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            importer,
            LedgerRequest::RegisterNonCatalogBook {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        for (idx, (buyer, buyer_key)) in [(buyer_a, &buyer_a_key), (buyer_b, &buyer_b_key)]
            .into_iter()
            .enumerate()
        {
            let _ = handle_ledger_request(
                buyer,
                LedgerRequest::Faucet,
                &mut engine,
                &mut challenges,
                &path,
            );
            let download_id = format!("dl-demand-{idx}");
            let resp = handle_ledger_request(
                buyer,
                LedgerRequest::OpenDownload {
                    book_size: 1000,
                    download_id: download_id.clone(),
                    book_id: Some("new-book".into()),
                },
                &mut engine,
                &mut challenges,
                &path,
            );
            assert!(matches!(resp, LedgerResponse::DownloadOpened { .. }));
            let buyer_id = buyer.to_string();
            let provider_id = provider.to_string();
            let signature = buyer_key
                .sign(&ledger_protocol::buyer_ack_payload(
                    &download_id,
                    &buyer_id,
                    "c1",
                    &provider_id,
                    100,
                ))
                .unwrap();
            let ack = arcanet_ledger::BuyerChunkAck {
                download_id: download_id.clone(),
                buyer: buyer_id,
                chunk_id: "c1".into(),
                provider_id,
                bytes: 100,
                buyer_signature: signature,
            };
            let resp = handle_ledger_request(
                buyer,
                LedgerRequest::SettleDownload {
                    download_id,
                    acks: vec![ack],
                },
                &mut engine,
                &mut challenges,
                &path,
            );
            assert!(matches!(resp, LedgerResponse::Settlement(_)));
        }
        assert!(engine.rewarded_books.contains("new-book"));
        assert_eq!(
            engine.ledger.balance(&importer.to_string()),
            arcanet_ledger::ArcParams::testnet().import_immediate_units
        );
        assert!(engine.ledger.is_conserved());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_registered_manifest_counts_storage_without_holder_list() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let peer_id = peer.to_string();
        let dir = std::env::temp_dir().join(format!(
            "arcanet-ledger-automanifest-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 41).unwrap();
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let shard_len = arcanet_core::canonical_shard_size(10_000) as u64;
        let data = vec![7u8; shard_len as usize];
        let chunk_id = blake3::hash(&data).to_hex().to_string();
        let entry = arcanet_ledger::InventoryEntry {
            manifest_id: "manifest-auto".into(),
            chunk_id: chunk_id.clone(),
            bytes: shard_len,
        };
        // Before registration the chunk has zero weight and is rejected.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![entry.clone()],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));

        let resp = handle_ledger_request(
            peer,
            LedgerRequest::RegisterManifests {
                manifests: vec![ledger_protocol::ManifestRegistration {
                    manifest_id: "manifest-auto".into(),
                    book_id: "b".repeat(64),
                    md5: String::new(),
                    original_size: 10_000,
                    chunks: vec![chunk_id.clone()],
                }],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![entry],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected challenge: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data,
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, shard_len);
            }
            other => panic!("unexpected proof response: {other:?}"),
        }
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::QueryHistory {
                peer: None,
                limit: 10,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::History {
                peer: target,
                entries,
            } => {
                assert_eq!(target, peer_id);
                assert!(entries.iter().any(|entry| entry.kind == "faucet"));
            }
            other => panic!("unexpected history response: {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_ledger_applies_new_runtime_params_without_resetting_state() {
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 30).unwrap();
        let network = engine.network_id.clone();
        let genesis = engine.genesis_hash.clone();
        engine.register_account("alice", false, 0);
        let mut params = arcanet_ledger::ArcParams::testnet();
        params.network_id = "should-not-replace".into();
        params.online_interval_min_secs = 60;
        params.online_interval_max_secs = 60;
        apply_runtime_ledger_params(&mut engine, params);
        assert_eq!(engine.params.online_interval_min_secs, 60);
        assert_eq!(engine.params.online_interval_max_secs, 60);
        assert_eq!(engine.network_id, network);
        assert_eq!(engine.params.network_id, network);
        assert_eq!(engine.genesis_hash, genesis);
        assert!(engine.accounts.contains_key("alice"));
    }

    #[test]
    fn transfer_protocol_burns_tax_and_persists_link() {
        let sender = PeerId::from(Keypair::generate_ed25519().public());
        let recipient = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-transfer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 15).unwrap();
        let mut challenges = HashMap::new();
        for peer in [sender, recipient] {
            let _ = handle_ledger_request(
                peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            sender,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            sender,
            LedgerRequest::Transfer {
                to: recipient.to_string(),
                amount_units: 100_000_000,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Transferred {
                net_units,
                tax_burned_units,
                balance_units,
                ..
            } => {
                assert_eq!(net_units, 90_000_000);
                assert_eq!(tax_burned_units, 10_000_000);
                assert_eq!(balance_units, 0);
            }
            other => panic!("unexpected transfer response: {other:?}"),
        }
        assert_eq!(engine.ledger.balance(&recipient.to_string()), 90_000_000);
        assert!(engine.are_transfer_linked(&sender.to_string(), &recipient.to_string()));
        assert!(engine.ledger.is_conserved());
        let loaded = arcanet_ledger::LedgerEngine::load(&path).unwrap().unwrap();
        assert!(loaded.are_transfer_linked(&sender.to_string(), &recipient.to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relay_checkpoint_signature_verifies_and_detects_tampering() {
        let relay_key = Keypair::generate_ed25519();
        let relay = PeerId::from(relay_key.public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-checkpoint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 14).unwrap();
        let mut challenges = HashMap::new();
        let response = handle_ledger_request(
            relay,
            LedgerRequest::QueryCheckpoint,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(!verify_checkpoint_signature(&response));
        let signed = sign_checkpoint_response(response, &relay_key, &relay);
        assert!(verify_checkpoint_signature(&signed));
        let tampered = match signed {
            LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq,
                hash,
                relay,
                relay_signature,
            } => LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq: seq + 1,
                hash,
                relay,
                relay_signature,
            },
            other => panic!("unexpected: {other:?}"),
        };
        assert!(!verify_checkpoint_signature(&tampered));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_rejects_invalid_ack_and_reset_is_relay_only() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let relay = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-security-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 13).unwrap();
        let mut challenges = HashMap::new();
        engine.register_account(&relay.to_string(), true, 0);
        for p in [peer, relay] {
            let _ = handle_ledger_request(
                p,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::OpenDownload {
                book_size: 1000,
                download_id: "dl-sec".into(),
                book_id: None,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let forged = arcanet_ledger::BuyerChunkAck {
            download_id: "dl-sec".into(),
            buyer: peer.to_string(),
            chunk_id: "c1".into(),
            provider_id: relay.to_string(),
            bytes: 100,
            buyer_signature: vec![0; 64],
        };
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SettleDownload {
                download_id: "dl-sec".into(),
                acks: vec![forged],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        assert!(engine.downloads.contains_key("dl-sec"));

        let old_genesis = engine.genesis_hash.clone();
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::ResetTestnet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        assert_eq!(engine.genesis_hash, old_genesis);
        let resp = handle_ledger_request(
            relay,
            LedgerRequest::ResetTestnet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        assert_ne!(engine.genesis_hash, old_genesis);
        assert!(engine.downloads.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_catalog_and_demand_protocol_roundtrip() {
        let alice = PeerId::from(Keypair::generate_ed25519().public());
        let bob = PeerId::from(Keypair::generate_ed25519().public());
        let carol = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-imp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 9).unwrap();
        let md5 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        engine.set_catalog(arcanet_ledger::CatalogSnapshot::from_md5s(1, [md5]));
        let mut challenges = HashMap::new();
        for peer in [&alice, &bob, &carol] {
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let resp = handle_ledger_request(
            alice,
            LedgerRequest::ClaimCatalogImport {
                books: vec![("book-1".into(), md5.into())],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::ImportGrant {
                granted,
                book_count,
                immediate_units,
                ..
            } => {
                assert!(granted);
                assert_eq!(book_count, 1);
                assert_eq!(immediate_units, 200_000);
            }
            other => panic!("unexpected grant: {other:?}"),
        }
        let resp = handle_ledger_request(
            alice,
            LedgerRequest::RegisterNonCatalogBook {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            bob,
            LedgerRequest::DemandDownload {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            resp,
            LedgerResponse::ImportGrant { granted: false, .. }
        ));
        let resp = handle_ledger_request(
            carol,
            LedgerRequest::DemandDownload {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            resp,
            LedgerResponse::ImportGrant { granted: true, .. }
        ));
        assert_eq!(
            engine.ledger.balance(&alice.to_string()),
            400_000,
            "catalog immediate + unlocked immediate"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn sleep_gap_detects_large_forward_jump_and_ignores_rollback() {
        let base = UNIX_EPOCH + Duration::from_secs(1_000);
        assert_eq!(
            sleep_wake_gap(base, base + Duration::from_secs(26)),
            Some(Duration::from_secs(26))
        );
        assert_eq!(sleep_wake_gap(base, base + Duration::from_secs(25)), None);
        assert_eq!(sleep_wake_gap(base, base + Duration::from_secs(5)), None);
        assert_eq!(sleep_wake_gap(base, base - Duration::from_secs(5)), None);
    }
}

#[cfg(test)]
mod listen_addr_tests {
    use super::*;

    #[test]
    fn filters_private_addresses_for_wan_peers_but_allows_local() {
        let public: Multiaddr = "/ip4/203.0.113.10/udp/61216/quic-v1".parse().unwrap();
        let private: Multiaddr = "/ip4/192.168.1.5/udp/61216/quic-v1".parse().unwrap();
        let loopback: Multiaddr = "/ip4/127.0.0.1/tcp/61216".parse().unwrap();
        let unspecified: Multiaddr = "/ip4/0.0.0.0/tcp/61216".parse().unwrap();
        let remote_public: Multiaddr = "/ip4/198.51.100.20/udp/5000/quic-v1".parse().unwrap();
        let remote_local: Multiaddr = "/ip4/127.0.0.1/udp/5301/quic-v1".parse().unwrap();
        let remote_lan: Multiaddr = "/ip4/192.168.1.20/udp/5301/quic-v1".parse().unwrap();

        assert!(allow_listen_addr(Some(&remote_public), &public));
        assert!(!allow_listen_addr(Some(&remote_public), &private));
        assert!(!allow_listen_addr(Some(&remote_public), &loopback));
        assert!(!allow_listen_addr(Some(&remote_public), &unspecified));
        assert!(allow_listen_addr(Some(&remote_local), &private));
        assert!(allow_listen_addr(Some(&remote_local), &loopback));
        assert!(!allow_listen_addr(Some(&remote_local), &unspecified));
        assert!(allow_listen_addr(Some(&remote_lan), &private));
        assert!(!allow_listen_addr(Some(&remote_lan), &loopback));
    }
}

#[cfg(test)]
mod download_output_tests {
    use super::*;

    #[test]
    fn directory_output_generates_title_and_infers_pdf_extension() {
        let bytes = b"%PDF-1.4\nhello";
        let encoded = encode_book(bytes).unwrap();
        let metadata = BookMetadata {
            title: "资治通鉴（11）".into(),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("arcanet-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = resolve_download_output(&dir, bytes, &encoded.manifest, &metadata, Some("abcd"));
        assert_eq!(out.parent(), Some(dir.as_path()));
        assert_eq!(
            out.file_name().and_then(|n| n.to_str()),
            Some("资治通鉴（11）.pdf")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directory_output_prefers_original_filename_over_md5() {
        let bytes = b"first round test";
        let encoded = encode_book(bytes).unwrap();
        let metadata = BookMetadata {
            title: "ignored title".into(),
            format: Some("txt".into()),
            original_filename: Some("第一期第一轮测试-上传-小明.txt".into()),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("arcanet-dl-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = resolve_download_output(
            &dir,
            bytes,
            &encoded.manifest,
            &metadata,
            Some("8884e01d08c5827b0c9f8a6111e27415"),
        );
        assert_eq!(
            out.file_name().and_then(|n| n.to_str()),
            Some("第一期第一轮测试-上传-小明.txt")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_filepath_extension_wins_and_epub_is_detected_without_metadata() {
        let bytes = b"PK\x03\x04mimetypeapplication/epub+zip";
        let encoded = encode_book(bytes).unwrap();
        let with_source = BookMetadata {
            title: "Book".into(),
            sources: vec![arcanet_core::SourceRef {
                source: "test".into(),
                aacid: None,
                filepath: Some("dir/book.epub".into()),
                md5: None,
                filesize: None,
            }],
            ..Default::default()
        };
        let out = resolve_download_output(
            Path::new("out/book.bin"),
            bytes,
            &encoded.manifest,
            &with_source,
            None,
        );
        assert_eq!(out, PathBuf::from("out/book.epub"));

        let no_meta = BookMetadata::default();
        let out = resolve_download_output(
            Path::new("out/book"),
            bytes,
            &encoded.manifest,
            &no_meta,
            None,
        );
        assert_eq!(out, PathBuf::from("out/book.epub"));
    }
}
