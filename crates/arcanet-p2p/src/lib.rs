pub mod chunk;
pub mod placement;

use anyhow::{bail, Context, Result};
use arcanet_core::{
    chunk_id_of, decode_book, encode_book, BookMetadata, Chunk, ChunkRequest, CoreManifest,
    ManifestEnvelope, PaymentProvider, ZeroCostPaymentProvider,
};
use arcanet_storage::Vault;
use futures::StreamExt;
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
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{error, info, warn};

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
/// Task state machine tick.
const TASK_TICK: Duration = Duration::from_secs(2);
/// Maximum send attempts per chunk before an upload fails.
const MAX_ATTEMPTS: u32 = 30;
/// Maximum concurrent outbound chunk fetches during download.
const MAX_INFLIGHT_FETCH: usize = 16;
/// Abort a download if no new chunk has been collected for this long.
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(180);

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
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub manifest: PathBuf,
    pub output: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RebalanceOptions {
    pub manifests_dir: PathBuf,
    pub dry_run: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum PeerTask {
    Upload(UploadOptions),
    Download(DownloadOptions),
    Rebalance(RebalanceOptions),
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

fn announce_vault_chunks(
    kad: &mut kad::Behaviour<kad::store::MemoryStore>,
    vault: &Vault,
) -> usize {
    let Ok(ids) = vault.list_chunk_ids() else {
        return 0;
    };
    for id in &ids {
        let key = kad::RecordKey::new(&id.as_bytes());
        let _ = kad.start_providing(key);
    }
    ids.len()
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
}

/// Serves a chunk protocol request from the local vault.
fn handle_chunk_request(
    vault: &Vault,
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
    }
}

fn response_summary(response: &ChunkProtocolResponse) -> String {
    match response {
        ChunkProtocolResponse::Chunk { chunk_id, data } => {
            format!("Chunk({}, {} bytes)", short_id(chunk_id), data.len())
        }
        ChunkProtocolResponse::Stored { chunk_id } => format!("Stored({})", short_id(chunk_id)),
        ChunkProtocolResponse::NotFound { chunk_id } => format!("NotFound({})", short_id(chunk_id)),
        ChunkProtocolResponse::Error { message } => format!("Error({message})"),
    }
}

pub async fn run_relay_node(
    keypair: Keypair,
    port: u16,
    public_ip: Option<String>,
    vault: Arc<Vault>,
) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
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
                identify: identify::Behaviour::new(identify::Config::new(
                    PROTO_ID.into(),
                    kp.public(),
                )),
                ping: ping::Behaviour::new(
                    ping::Config::new().with_interval(Duration::from_secs(15)),
                ),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
                chunk: chunk::chunk_behaviour(),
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

    let mut announced_existing = false;
    loop {
        match swarm.select_next_some().await {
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
                if !announced_existing && swarm.connected_peers().next().is_some() {
                    let count = announce_vault_chunks(&mut swarm.behaviour_mut().kademlia, &vault);
                    announced_existing = true;
                    if count > 0 {
                        info!("[Provider] 已公告本地 {} 个分片", count);
                    }
                }
            }
            SwarmEvent::ConnectionClosed { peer_id, cause, .. } => {
                info!("[Disconnected] Peer={} cause={:?}", peer_id, cause);
            }
            SwarmEvent::Behaviour(RelayBehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            })) => {
                for addr in info.listen_addrs {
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
                        let stored_chunk = match &request {
                            ChunkProtocolRequest::Put { chunk_id, .. } => Some(chunk_id.clone()),
                            _ => None,
                        };
                        let response = handle_chunk_request(&vault, peer, request);
                        let stored_ok = matches!(response, ChunkProtocolResponse::Stored { .. });
                        if let Err(e) = swarm.behaviour_mut().chunk.send_response(channel, response)
                        {
                            warn!(
                                "[Chunk] 响应发送失败 peer={} err={:?}",
                                peer,
                                response_summary(&e)
                            );
                        }
                        if stored_ok {
                            if let Some(chunk_id) = stored_chunk {
                                announce_chunk(&mut swarm.behaviour_mut().kademlia, &chunk_id);
                            }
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
            _ => {}
        }
    }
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

struct RebalanceRun {
    opts: RebalanceOptions,
    initialized: bool,
    jobs: Vec<RebalanceJob>,
    in_flight: HashMap<OutboundRequestId, usize>,
    /// Chunk ids that placement assigns to this node for at least one book;
    /// they must not be deleted even if another book assigns them remotely.
    keep_local: HashSet<String>,
    pushed: usize,
    failed: usize,
    freed_bytes: u64,
    wait_logged: Option<usize>,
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
    collected: HashMap<String, Vec<u8>>,
    pending: HashMap<String, PendingFetch>,
    in_flight: HashMap<OutboundRequestId, String>,
    total: usize,
    initialized: bool,
    last_progress: Instant,
    provider_queries: HashMap<kad::QueryId, String>,
    provider_tried_queries: HashSet<String>,
    known_providers: HashMap<String, Vec<PeerId>>,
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

enum PeerTaskState {
    UploadWait { opts: UploadOptions },
    Uploading(UploadSending),
    Downloading(DownloadRun),
    Rebalancing(RebalanceRun),
}

enum TaskDrive {
    Continue,
    Finished,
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
                        dl.pending.remove(&chunk_id);
                        dl.collected.insert(chunk_id.clone(), data);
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
    }
}

fn drive_task(
    swarm: &mut Swarm<PeerBehaviour>,
    vault: &Vault,
    state: &mut PeerTaskState,
    bootstraps: &[Multiaddr],
    peer_rtts: &HashMap<PeerId, Duration>,
) -> Result<TaskDrive> {
    match state {
        PeerTaskState::UploadWait { opts } => {
            // Wait until explicit targets (or at least one bootstrap relay) are connected.
            if !opts.targets.is_empty() {
                let not_ready: Vec<String> = opts
                    .targets
                    .iter()
                    .filter(|p| *p != swarm.local_peer_id() && !swarm.is_connected(p))
                    .map(|p| p.to_string())
                    .collect();
                if !not_ready.is_empty() {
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
                    return Ok(TaskDrive::Continue);
                }
            }

            let local = *swarm.local_peer_id();
            let targets: Vec<PeerId> = if opts.targets.is_empty() {
                let mut peers: Vec<PeerId> = swarm
                    .connected_peers()
                    .copied()
                    .filter(|p| *p != local)
                    .collect();
                peers.sort_by_key(|p| p.to_string());
                peers
            } else {
                let mut seen = HashSet::new();
                opts.targets
                    .iter()
                    .copied()
                    .filter(|p| *p != local && seen.insert(*p))
                    .collect()
            };

            let file_data = fs::read(&opts.file)
                .with_context(|| format!("读取待上传文件失败: {}", opts.file.display()))?;
            let encoded = encode_book(&file_data)?;
            let metadata = BookMetadata {
                title: opts.title.clone(),
                author: opts.author.clone(),
                md5: Some(encoded.md5.clone()),
                sha256: Some(encoded.sha256.clone()),
                sources: Vec::new(),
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
                    "在线存储节点不足（当前 {} 个，至少需要 {} 个：本机 + {} 个在线节点），无法分散整书；请等待更多节点连接",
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

            *state = PeerTaskState::Uploading(UploadSending {
                opts: opts.clone(),
                manifest: encoded.manifest,
                metadata,
                chunks: encoded.chunks,
                pending,
                in_flight: HashMap::new(),
                total,
            });
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Uploading(up) => {
            if up.pending.is_empty() {
                let manifest_path = up
                    .opts
                    .manifest_out
                    .clone()
                    .unwrap_or_else(|| default_manifest_path(&up.opts.file));
                let envelope = ManifestEnvelope::new(up.manifest.clone(), up.metadata.clone())?;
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
                info!(
                    "[Upload] 完成: book_id={} manifest_id={} chunks={} manifest={}",
                    up.manifest.book_id,
                    envelope.manifest_id,
                    up.total,
                    manifest_path.display()
                );
                return Ok(TaskDrive::Finished);
            }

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
            Ok(TaskDrive::Continue)
        }
        PeerTaskState::Downloading(dl) => {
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
            // This lets downloads succeed when some storage nodes are offline.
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

            if dl.pending.is_empty() {
                let plaintext = decode_book(&dl.manifest, &dl.collected)?;
                let output = &dl.opts.output;
                if let Some(parent) = output.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                let tmp = PathBuf::from(format!("{}.part", output.display()));
                fs::write(&tmp, &plaintext)?;
                if output.exists() {
                    fs::remove_file(output)?;
                }
                fs::rename(&tmp, output)
                    .with_context(|| format!("写入输出文件失败: {}", output.display()))?;
                info!(
                    "[Download] 完成: book_id={} manifest_id={} size={} chunks={} output={}",
                    dl.manifest.book_id,
                    dl.manifest_id,
                    plaintext.len(),
                    dl.total,
                    output.display()
                );
                return Ok(TaskDrive::Finished);
            }

            if dl.last_progress.elapsed() > DOWNLOAD_STALL_TIMEOUT {
                bail!(
                    "下载长时间无进展（{} 秒内未获取到新分片）",
                    dl.last_progress.elapsed().as_secs()
                );
            }

            let mut connected: Vec<PeerId> = swarm.connected_peers().copied().collect();
            // Prefer peers with the lowest measured ping RTT so a slow/lossy relay
            // or far-away node does not block fast direct peers.
            connected.sort_by_key(|p| {
                (
                    peer_rtts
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
                    if !nodes.contains(&peer) {
                        nodes.push(peer);
                    }
                }
                let min_nodes = placement::min_storage_nodes(4);
                if nodes.len() < min_nodes {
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
                let mut keep_local: HashSet<String> = HashSet::new();
                for path in manifest_files {
                    let Ok(json) = fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(envelope) = ManifestEnvelope::from_json(&json) else {
                        continue;
                    };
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
                rb.keep_local = keep_local;
                rb.jobs = jobs;
                rb.initialized = true;
                info!(
                    "[Rebalance] 计划: 扫描 {} 个 manifest，需推送 {} 个分片到 {} 个节点，本地预计释放 {} 字节 (dry_run={})",
                    manifest_count,
                    rb.jobs.len(),
                    nodes.len(),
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
                    return Ok(TaskDrive::Finished);
                }
            }

            for job in rb.jobs.iter_mut() {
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

            if rb.jobs.iter().all(|job| job.done || job.failed) && rb.in_flight.is_empty() {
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
                rb.freed_bytes = freed;
                rb.pushed = removed;
                rb.failed = failed_jobs;
                info!(
                    "[Rebalance] 完成: 成功推送并释放本地 {} 个分片（任务 {} 个），失败 {} 个，本地释放 {} 字节；Vault 用量 {} / {} 字节",
                    removed,
                    rb.jobs.len(),
                    failed_jobs,
                    freed,
                    vault.usage_bytes()?,
                    vault.quota_bytes()
                );
                println!(
                    "[Rebalance] 完成: 成功推送并释放本地 {} 个分片，失败 {} 个，本地释放 {} 字节",
                    removed, failed_jobs, freed
                );
                return Ok(TaskDrive::Finished);
            }
            Ok(TaskDrive::Continue)
        }
    }
}

pub async fn run_peer_node(
    keypair: Keypair,
    port: u16,
    bootstraps: Vec<Multiaddr>,
    dial_peer: Option<PeerId>,
    vault: Arc<Vault>,
    task: Option<PeerTask>,
    exit_after_task: bool,
) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
    info!("=== ArcaNet Peer Node ===");
    info!("Local PeerId: {}", local_peer_id);

    let mut task_state: Option<PeerTaskState> = match task {
        Some(PeerTask::Upload(opts)) => Some(PeerTaskState::UploadWait { opts }),
        Some(PeerTask::Download(opts)) => {
            let json = fs::read_to_string(&opts.manifest)
                .with_context(|| format!("读取 manifest 文件失败: {}", opts.manifest.display()))?;
            let envelope = ManifestEnvelope::from_json(&json)?;
            let manifest_id = envelope.manifest_id.clone();
            let manifest = envelope.core;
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
            Some(PeerTaskState::Downloading(DownloadRun {
                opts,
                manifest_id,
                manifest,
                collected: HashMap::new(),
                pending,
                in_flight: HashMap::new(),
                total,
                initialized: false,
                last_progress: Instant::now(),
                provider_queries: HashMap::new(),
                provider_tried_queries: HashSet::new(),
                known_providers: HashMap::new(),
            }))
        }
        Some(PeerTask::Rebalance(opts)) => Some(PeerTaskState::Rebalancing(RebalanceRun {
            opts,
            initialized: false,
            jobs: Vec::new(),
            in_flight: HashMap::new(),
            keep_local: HashSet::new(),
            pushed: 0,
            failed: 0,
            freed_bytes: 0,
            wait_logged: None,
        })),
        None => None,
    };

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
                identify: identify::Behaviour::new(identify::Config::new(
                    PROTO_ID.into(),
                    kp.public(),
                )),
                ping: ping::Behaviour::new(
                    ping::Config::new().with_interval(Duration::from_secs(15)),
                ),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
                chunk: chunk::chunk_behaviour(),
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
    let mut announced_existing = false;

    // 周期重试（首次 tick 立即触发）：保证拨号失败 / 中继预约丢失后能自动恢复
    let mut retry = tokio::time::interval(NETWORK_RETRY_INTERVAL);
    let mut task_tick = tokio::time::interval(TASK_TICK);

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
                        let is_relayed = endpoint.get_remote_address().to_string().contains("/p2p-circuit");
                        info!(
                            "[Connected] Peer={} | Type={} | Addr={}",
                            peer_id,
                            if is_relayed { "RELAY" } else { "DIRECT" },
                            endpoint.get_remote_address()
                        );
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
                            let count =
                                announce_vault_chunks(&mut swarm.behaviour_mut().kademlia, &vault);
                            announced_existing = true;
                            if count > 0 {
                                info!("[Provider] 已公告本地 {} 个分片", count);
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
                                    let response = handle_chunk_request(&vault, peer, request);
                                    let stored_ok = matches!(response, ChunkProtocolResponse::Stored { .. });
                                    if let Err(e) = swarm.behaviour_mut().chunk.send_response(channel, response) {
                                        warn!("[Chunk] 响应发送失败 peer={} err={:?}", peer, response_summary(&e));
                                    }
                                    if stored_ok {
                                        if let Some(chunk_id) = stored_chunk {
                                            announce_chunk(&mut swarm.behaviour_mut().kademlia, &chunk_id);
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
                        kad::Event::OutboundQueryProgressed { id, result, .. },
                    )) => {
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
                            }
                    }
                    _ => {}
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
            }
            _ = task_tick.tick(), if task_state.is_some() => {
                if let Some(state) = task_state.as_mut() {
                    let outcome = drive_task(&mut swarm, &vault, state, &bootstraps, &peer_rtts);
                    match outcome {
                        Ok(TaskDrive::Continue) => {}
                        Ok(TaskDrive::Finished) => {
                            task_state = None;
                            if exit_after_task {
                                return Ok(());
                            }
                        }
                        Err(e) => {
                            task_state = None;
                            error!("[Task] 任务失败: {:#}", e);
                            if exit_after_task {
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
    }
}
