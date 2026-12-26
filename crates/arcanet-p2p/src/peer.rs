//! Peer node event loop, provider announcement queue, and chunk serving.

use crate::chunk::{self, ChunkBehaviour, ChunkProtocolRequest, ChunkProtocolResponse};
use crate::ledger_protocol::{self, LedgerBehaviour, LedgerRequest, LedgerResponse};
use crate::ledger_sync::{
    build_subchunk_merkle_proof, collect_legacy_ledger_inventory, flush_ledger_import_claims,
    inventory_protocol_incompatible, select_ledger_relay, verify_download_voucher, InventoryUpload,
    LedgerCommand, LEDGER_COMMAND_TX,
};
use crate::manifest_store::ManifestStore;
use crate::peer_tasks::{
    abort_download_escrow, drive_task, handle_chunk_response, handle_outbound_failure, task_to_state,
    upload_failure_from_state, PeerObservations, PeerTaskState, TaskDrive,
};
use crate::types::{
    short_id, sleep_wake_gap, task_label, DaemonStatus, ManifestPaths, PeerRunMode, PeerSnapshot,
    PeerTask, HEARTBEAT_INTERVAL, NETWORK_RETRY_INTERVAL, PROTO_ID, PROTO_KAD, TASK_TICK,
};
use anyhow::Result;
use arcanet_core::{seal_manifest_blob, ManifestEnvelope};
use arcanet_storage::Vault;
use futures::StreamExt;
use libp2p::{
    autonat, dcutr, identify,
    identity::Keypair,
    kad,
    multiaddr::Protocol,
    noise, ping, relay,
    request_response::{self, OutboundRequestId},
    swarm::{dial_opts::DialOpts, NetworkBehaviour, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId, StreamProtocol, SwarmBuilder,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{debug, error, info, warn};

pub(crate) fn announce_chunk(kad: &mut kad::Behaviour<kad::store::MemoryStore>, chunk_id: &str) {
    let key = kad::RecordKey::new(&chunk_id.as_bytes());
    if let Err(e) = kad.start_providing(key) {
        warn!("[Provider] 公告分片 {} 失败: {}", short_id(chunk_id), e);
    }
}

pub(crate) fn stop_announce_chunk(kad: &mut kad::Behaviour<kad::store::MemoryStore>, chunk_id: &str) {
    let key = kad::RecordKey::new(&chunk_id.as_bytes());
    kad.stop_providing(&key);
}

pub(crate) fn is_chunk_filename(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Lazily walks vault bucket directories so provider announcements never load
/// all chunk IDs into memory at once.
pub(crate) struct VaultProviderFeed {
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

pub(crate) fn announce_manifest(kad: &mut kad::Behaviour<kad::store::MemoryStore>, lookup_key: &str) {
    let key = kad::RecordKey::new(&lookup_key.as_bytes());
    if let Err(e) = kad.start_providing(key) {
        warn!("[Manifest] 公告 {} 失败: {}", short_id(lookup_key), e);
    }
}

/// Scan local manifests, make sure each MD5 manifest has a locally stored
/// encrypted blob, and queue its lookup key for throttled provider announcement.
pub(crate) fn prepare_local_manifest_providers(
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


pub(crate) enum VoucherPolicy<'a> {
    Disabled,
    RequireRelayTicket {
        trusted_relays: &'a HashSet<PeerId>,
    },
}

pub(crate) fn handle_chunk_request_with_policy(
    vault: &Vault,
    manifests: &ManifestStore,
    peer: PeerId,
    request: ChunkProtocolRequest,
    voucher_policy: VoucherPolicy<'_>,
) -> ChunkProtocolResponse {
    match request {
        ChunkProtocolRequest::Get(req) => {
            if let VoucherPolicy::RequireRelayTicket { trusted_relays } = voucher_policy {
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if let Err(reason) =
                    verify_download_voucher(&req.voucher, &peer, trusted_relays, now_unix)
                {
                    warn!(
                        "[Chunk] 拒绝未授权分片请求 {} (请求方 {}): {}",
                        short_id(&req.chunk_id),
                        peer,
                        reason
                    );
                    return ChunkProtocolResponse::Error {
                        message: format!("payment voucher rejected: {reason}"),
                    };
                }
            }
            match vault.get_chunk(&req.chunk_id) {
                Ok(Some(data)) => {
                    debug!(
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
                    debug!(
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
            }
        }
        ChunkProtocolRequest::Put {
            chunk_id,
            data,
            voucher: _,
        } => match vault.put_chunk(&chunk_id, &data) {
            Ok(()) => {
                debug!(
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
                debug!(
                    "[Manifest] 发送加密 Manifest {} ({} 字节) -> {}",
                    short_id(&lookup_key),
                    blob.len(),
                    peer
                );
                ChunkProtocolResponse::ManifestBlob { lookup_key, blob }
            }
            Ok(None) => {
                debug!(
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

pub(crate) fn response_summary(response: &ChunkProtocolResponse) -> String {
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


pub(crate) fn relay_agent_version() -> String {
    format!("arcanet-relay/{}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn peer_agent_version() -> String {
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
pub(crate) fn allow_listen_addr(remote: Option<&Multiaddr>, listen_addr: &Multiaddr) -> bool {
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
pub(crate) fn multiaddr_is_dialable(addr: &Multiaddr) -> bool {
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

pub(crate) fn refresh_daemon_vault_stats(status: &Arc<Mutex<DaemonStatus>>, vault: &Vault) {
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
    let primary_ledger_relay = std::env::var("ARCANET_LEDGER_PRIMARY_RELAY")
        .ok()
        .and_then(|raw| raw.trim().parse::<PeerId>().ok());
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
    let mut pending_import_claims: VecDeque<(String, String)> = VecDeque::new();
    let mut import_claims_in_flight: HashMap<OutboundRequestId, Vec<(String, String)>> =
        HashMap::new();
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
                        if ledger_client_enabled
                            && !ledger_registered
                            && (boot_ids.contains(&peer_id)
                                || primary_ledger_relay == Some(peer_id))
                        {
                            if let Some(relay) =
                                select_ledger_relay(&bootstraps, &swarm, primary_ledger_relay)
                            {
                                let _ = swarm
                                    .behaviour_mut()
                                    .ledger
                                    .send_request(&relay, LedgerRequest::Register);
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
                                debug!("[Ping] Peer={} RTT={:?}", peer, rtt);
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
                                    let trusted_relays: HashSet<PeerId> = boot_ids
                                        .iter()
                                        .chain(relay_peers.iter())
                                        .copied()
                                        .collect();
                                    let policy = if ledger_client_enabled {
                                        VoucherPolicy::RequireRelayTicket {
                                            trusted_relays: &trusted_relays,
                                        }
                                    } else {
                                        VoucherPolicy::Disabled
                                    };
                                    let response = handle_chunk_request_with_policy(
                                        &vault,
                                        &manifest_store,
                                        peer,
                                        request,
                                        policy,
                                    );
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
                                        debug!(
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
                                        debug!(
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
                                        nonce,
                                        proof_mode,
                                    } => match vault.get_chunk(&chunk_id) {
                                        Ok(Some(data)) => {
                                            let (proof_mode, data, subchunk_merkle) =
                                                if proof_mode == "subchunk_merkle" {
                                                    let (leaf, proof) =
                                                        build_subchunk_merkle_proof(&data, nonce);
                                                    ("subchunk_merkle".into(), leaf, proof)
                                                } else {
                                                    ("chunk".into(), data, Vec::new())
                                                };
                                            let _ = swarm.behaviour_mut().ledger.send_request(
                                                &peer,
                                                LedgerRequest::SubmitStorageProof {
                                                    challenge_id,
                                                    chunk_id,
                                                    data,
                                                    proof_mode,
                                                    subchunk_merkle,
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
                                        import_claims_in_flight.remove(&request_id);
                                        if message == "registered" {
                                            ledger_registered = true;
                                            if !pending_import_claims.is_empty() {
                                                if let Some(relay) = select_ledger_relay(
                                                    &bootstraps,
                                                    &swarm,
                                                    primary_ledger_relay,
                                                ) {
                                                    flush_ledger_import_claims(
                                                        &mut swarm.behaviour_mut().ledger,
                                                        relay,
                                                        &manifest_dir,
                                                        &mut pending_import_claims,
                                                        &mut import_claims_in_flight,
                                                        &mut manifest_reg_seen,
                                                    );
                                                }
                                            }
                                        } else if message.starts_with("candidates registered:") {
                                            info!("[Ledger] 非目录候选书已登记到账本: {message}");
                                        } else if message.contains("no storage inventory") {
                                            debug!("[Ledger] 存储挑战续期跳过: {message}");
                                        }
                                    }
                                    LedgerResponse::ImportGrant {
                                        granted,
                                        batch_id,
                                        book_count,
                                        immediate_units,
                                        remaining_units,
                                    } => {
                                        import_claims_in_flight.remove(&request_id);
                                        if granted {
                                            info!(
                                                "[Ledger] 目录导入激励已发放: books={} immediate={} units remaining={} units batch={}",
                                                book_count,
                                                immediate_units,
                                                remaining_units,
                                                batch_id.as_deref().unwrap_or("-")
                                            );
                                        }
                                    }
                                    LedgerResponse::DownloadOpened {
                                        download_id,
                                        price_units,
                                        ticket,
                                    } => {
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if dl.ledger_download_id.as_deref()
                                                == Some(download_id.as_str())
                                            {
                                                dl.ledger_open_confirmed = true;
                                                dl.ledger_open_request = None;
                                                dl.ledger_price_units = Some(price_units);
                                                dl.ledger_ticket = ticket;
                                            }
                                        }
                                    }
                                    LedgerResponse::Settlement(outcome) => {
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if dl.ledger_settle_request == Some(request_id)
                                                || (dl.ledger_settled
                                                    && dl.ledger_settlement.is_none())
                                            {
                                                dl.ledger_settle_request = None;
                                                dl.ledger_settlement = Some(outcome);
                                            }
                                        } else if outcome.refund_units > 0 {
                                            info!(
                                                "[Ledger] 下载失败托管已全额退回: refund={}",
                                                arcanet_ledger::format_arc(outcome.refund_units)
                                            );
                                        }
                                    }
                                    LedgerResponse::Error { message } => {
                                        let failed_claim =
                                            import_claims_in_flight.remove(&request_id);
                                        if message.contains("register first") {
                                            ledger_registered = false;
                                            if let Some(books) = failed_claim {
                                                pending_import_claims.extend(books);
                                            }
                                            let _ = swarm
                                                .behaviour_mut()
                                                .ledger
                                                .send_request(&peer, LedgerRequest::Register);
                                        } else if let Some(_) = failed_claim {
                                            warn!("[Ledger] 导入激励申报失败: {message}");
                                        }
                                        if message.contains("storage proof failed") {
                                            warn!("[Ledger] 存储挑战应答失败：relay 校验未通过");
                                        }
                                        if let Some(PeerTaskState::Downloading(dl)) =
                                            task_state.as_mut()
                                        {
                                            if dl.ledger_open_request == Some(request_id) {
                                                dl.ledger_failure = Some(message.clone());
                                            }
                                            if dl.ledger_settle_request == Some(request_id) {
                                                dl.ledger_settle_request = None;
                                                dl.ledger_settle_error = Some(message);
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
                            if let Some(books) = import_claims_in_flight.remove(&request_id) {
                                pending_import_claims.extend(books);
                            }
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
                                if dl.ledger_settle_request == Some(request_id) {
                                    dl.ledger_settle_request = None;
                                    dl.ledger_settle_error =
                                        Some(format!("结算请求发送失败: {error}"));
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
                        debug!("[Retry] 重新连接已知 peer {}", peer);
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
                    let relay = crate::ledger_sync::select_ledger_relay(
                        &bootstraps,
                        &swarm,
                        primary_ledger_relay,
                    );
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
                    let relay = crate::ledger_sync::select_ledger_relay(
                        &bootstraps,
                        &swarm,
                        primary_ledger_relay,
                    );
                    if let Some(relay) = relay {
                        if !ledger_registered {
                            let _ = swarm
                                .behaviour_mut()
                                .ledger
                                .send_request(&relay, LedgerRequest::Register);
                        } else {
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
                            flush_ledger_import_claims(
                                &mut swarm.behaviour_mut().ledger,
                                relay,
                                &manifest_dir,
                                &mut pending_import_claims,
                                &mut import_claims_in_flight,
                                &mut manifest_reg_seen,
                            );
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
                    let relay = crate::ledger_sync::select_ledger_relay(
                        &bootstraps,
                        &swarm,
                        primary_ledger_relay,
                    );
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
                        import_claim_queue: &mut pending_import_claims,
                        import_claims_in_flight: &mut import_claims_in_flight,
                        manifest_reg_seen: &mut manifest_reg_seen,
                        ledger_keypair: Some(&ledger_keypair),
                        ledger_enabled: ledger_client_enabled,
                        ledger_registered,
                        primary_ledger_relay,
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
                            abort_download_escrow(
                                state,
                                &mut swarm,
                                &bootstraps,
                                ledger_client_enabled,
                                primary_ledger_relay,
                            );
                            if ledger_client_enabled
                                && ledger_registered
                                && !pending_import_claims.is_empty()
                            {
                                if let Some(relay) = select_ledger_relay(
                                    &bootstraps,
                                    &swarm,
                                    primary_ledger_relay,
                                ) {
                                    flush_ledger_import_claims(
                                        &mut swarm.behaviour_mut().ledger,
                                        relay,
                                        &manifest_dir,
                                        &mut pending_import_claims,
                                        &mut import_claims_in_flight,
                                        &mut manifest_reg_seen,
                                    );
                                }
                            }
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

    #[test]
    fn chunk_serving_enforces_relay_ticket_when_ledger_policy_enabled() {
        let dir = std::env::temp_dir().join(format!("arcanet-voucher-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vault = Vault::open(dir.join("vault"), 1024 * 1024).unwrap();
        let manifests = ManifestStore::new(dir.join("manifest_blobs"));
        let chunk_data = b"hello paid chunk".to_vec();
        let chunk_id = blake3::hash(&chunk_data).to_hex().to_string();
        vault.put_chunk(&chunk_id, &chunk_data).unwrap();

        let relay_kp = Keypair::generate_ed25519();
        let relay_peer = PeerId::from(relay_kp.public());
        let buyer_peer = PeerId::from(Keypair::generate_ed25519().public());
        let mut trusted = HashSet::new();
        trusted.insert(relay_peer);

        // Free mode allows empty voucher.
        let free_resp = handle_chunk_request_with_policy(
            &vault,
            &manifests,
            buyer_peer,
            ChunkProtocolRequest::Get(arcanet_core::ChunkRequest {
                chunk_id: chunk_id.clone(),
                voucher: Vec::new(),
            }),
            VoucherPolicy::Disabled,
        );
        assert!(matches!(free_resp, ChunkProtocolResponse::Chunk { .. }));

        // Ledger mode rejects empty voucher.
        let denied = handle_chunk_request_with_policy(
            &vault,
            &manifests,
            buyer_peer,
            ChunkProtocolRequest::Get(arcanet_core::ChunkRequest {
                chunk_id: chunk_id.clone(),
                voucher: Vec::new(),
            }),
            VoucherPolicy::RequireRelayTicket {
                trusted_relays: &trusted,
            },
        );
        assert!(matches!(denied, ChunkProtocolResponse::Error { .. }));

        // Ledger mode accepts a relay-signed DownloadTicket.
        let expires_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        let payload = ledger_protocol::download_ticket_payload(
            "dl-1",
            &buyer_peer.to_string(),
            "m-1",
            &relay_peer.to_string(),
            expires_unix,
        );
        let ticket = ledger_protocol::DownloadTicket {
            download_id: "dl-1".into(),
            buyer: buyer_peer.to_string(),
            manifest_id: "m-1".into(),
            relay: relay_peer.to_string(),
            expires_unix,
            relay_signature: relay_kp.sign(&payload).unwrap(),
        };
        let voucher = cbor4ii::serde::to_vec(Vec::new(), &ticket).unwrap();
        let allowed = handle_chunk_request_with_policy(
            &vault,
            &manifests,
            buyer_peer,
            ChunkProtocolRequest::Get(arcanet_core::ChunkRequest {
                chunk_id,
                voucher,
            }),
            VoucherPolicy::RequireRelayTicket {
                trusted_relays: &trusted,
            },
        );
        assert!(matches!(allowed, ChunkProtocolResponse::Chunk { .. }));
        let _ = fs::remove_dir_all(&dir);
    }
}

