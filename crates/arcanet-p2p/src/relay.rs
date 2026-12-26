//! Public VPS relay/bootstrap node loop and peer bookkeeping.

use crate::chunk::{self, ChunkBehaviour, ChunkProtocolRequest, ChunkProtocolResponse};
use crate::ledger_protocol::{self, LedgerBehaviour, LedgerRequest, LedgerResponse};
use crate::ledger_sync::{
    apply_runtime_ledger_params, handle_ledger_request_with_merkle, is_readonly_mirror_blocked,
    load_catalog_snapshot, load_manifest_registry, resolve_data_path, sign_relay_ledger_response,
    verify_and_apply_snapshot, LedgerCommand, PendingStorageChallenge, LEDGER_COMMAND_TX,
};
use crate::peer::{allow_listen_addr, relay_agent_version, response_summary};
use crate::types::{
    short_id, PROTO_ID, PROTO_KAD, RELAY_MAX_CIRCUIT_BYTES, RELAY_MAX_CIRCUIT_DURATION,
};
use anyhow::{bail, Result};
use futures::StreamExt;
use libp2p::{
    autonat, identify,
    identity::Keypair,
    kad, noise, ping, relay,
    request_response,
    swarm::{dial_opts::DialOpts, NetworkBehaviour, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId, StreamProtocol, SwarmBuilder,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

fn primary_relay_dial_opts(primary_peer: PeerId, primary_addrs: &[Multiaddr]) -> DialOpts {
    if primary_addrs.is_empty() {
        DialOpts::peer_id(primary_peer).build()
    } else {
        DialOpts::peer_id(primary_peer)
            .addresses(primary_addrs.to_vec())
            .extend_addresses_through_behaviour()
            .build()
    }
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
    let configured_primary = if ledger_config.primary_relay.trim().is_empty() {
        None
    } else {
        match ledger_config.primary_relay.trim().parse::<PeerId>() {
            Ok(pid) => Some(pid),
            Err(e) => {
                warn!(
                    "[Ledger] ledger.primary_relay '{}' 不是有效 PeerId: {e}",
                    ledger_config.primary_relay
                );
                None
            }
        }
    };
    let mirror_of = configured_primary.filter(|pid| *pid != local_peer_id);
    let primary_addrs: Vec<Multiaddr> = ledger_config
        .primary_relay_addrs
        .iter()
        .filter_map(|raw| match raw.trim().parse::<Multiaddr>() {
            Ok(addr) => Some(addr),
            Err(e) => {
                warn!("[Ledger] 无效的 primary_relay_addrs '{}': {e}", raw);
                None
            }
        })
        .collect();
    if let Some(primary_peer) = mirror_of {
        if ledger_engine.is_some() {
            if let Err(e) = swarm.dial(primary_relay_dial_opts(primary_peer, &primary_addrs)) {
                warn!("[Ledger] 连接主账本中继 {} 失败: {e}", primary_peer);
            }
        }
    }
    if let Some(engine) = &ledger_engine {
        let role_label = match mirror_of {
            Some(primary_peer) => format!("mirror-of:{primary_peer}"),
            None if ledger_config.allow_single_relay => "primary-single-relay-testnet".into(),
            None => "primary".into(),
        };
        info!(
            "[Relay] 仅中继/发现模式，不存储书籍分片或 Manifest；已记录 {} 个见过 PeerId；账本网络={} genesis={} role={} online_interval={}-{}s",
            seen_peers.len(),
            engine.network_id,
            short_id(&engine.genesis_hash),
            role_label,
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
    let mut ledger_merkle_roots: HashMap<String, [u8; 32]> = HashMap::new();
    let mut mirror_sync_request: Option<request_response::OutboundRequestId> = None;
    let mut next_mirror_sync_due = Instant::now();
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
                request_response::Event::Message { peer, message } => match message {
                    request_response::Message::Request {
                        request, channel, ..
                    } => {
                        let response = if let Some(primary_peer) =
                            mirror_of.filter(|_| is_readonly_mirror_blocked(&request))
                        {
                            LedgerResponse::Error {
                                message: format!(
                                    "mirror relay is read-only; send mutations to primary relay {primary_peer}"
                                ),
                            }
                        } else {
                            match ledger_engine.as_mut() {
                                Some(engine) => handle_ledger_request_with_merkle(
                                    peer,
                                    request,
                                    engine,
                                    &mut ledger_challenges,
                                    &mut ledger_merkle_roots,
                                    &ledger_path,
                                ),
                                None => LedgerResponse::Error {
                                    message: "ledger disabled on this relay".into(),
                                },
                            }
                        };
                        let response =
                            sign_relay_ledger_response(response, &relay_keypair, &local_peer_id);
                        if let Err(e) = swarm
                            .behaviour_mut()
                            .ledger
                            .send_response(channel, response)
                        {
                            warn!("[Ledger] 响应发送失败 peer={} err={:?}", peer, e);
                        }
                    }
                    request_response::Message::Response {
                        request_id,
                        response,
                    } => {
                        if Some(request_id) == mirror_sync_request {
                            mirror_sync_request = None;
                            if let (Some(primary_peer), Some(engine)) =
                                (mirror_of, ledger_engine.as_mut())
                            {
                                match verify_and_apply_snapshot(
                                    &response,
                                    &primary_peer,
                                    &ledger_path,
                                ) {
                                    Ok(Some(updated)) => {
                                        info!(
                                            "[Ledger] 镜像账本已从主中继 {} 同步 (seq={} checkpoint={})",
                                            primary_peer,
                                            updated.event_count(),
                                            short_id(&updated.checkpoint_hash())
                                        );
                                        *engine = updated;
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        warn!("[Ledger] 主中继快照同步失败: {e}");
                                    }
                                }
                            }
                        }
                    }
                },
                request_response::Event::OutboundFailure {
                    request_id,
                    peer,
                    error,
                    ..
                } => {
                    if Some(request_id) == mirror_sync_request {
                        mirror_sync_request = None;
                    }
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
                    let response = if let Some(primary_peer) =
                        mirror_of.filter(|_| is_readonly_mirror_blocked(&command.request))
                    {
                        LedgerResponse::Error {
                            message: format!(
                                "mirror relay is read-only; send mutations to primary relay {primary_peer}"
                            ),
                        }
                    } else {
                        match ledger_engine.as_mut() {
                            Some(engine) => handle_ledger_request_with_merkle(
                                local_peer_id,
                                command.request,
                                engine,
                                &mut ledger_challenges,
                                &mut ledger_merkle_roots,
                                &ledger_path,
                            ),
                            None => LedgerResponse::Error {
                                message: "ledger disabled on this relay".into(),
                            },
                        }
                    };
                    let response =
                        sign_relay_ledger_response(response, &relay_keypair, &local_peer_id);
                    let _ = command.reply.send(response);
                }
            }
            _ = ledger_tick.tick() => {
                ledger_challenges.retain(|_, challenge| {
                    challenge.created.elapsed() < Duration::from_secs(300)
                });
                if let Some(primary_peer) = mirror_of {
                    if let Some(engine) = ledger_engine.as_ref() {
                        if Instant::now() >= next_mirror_sync_due {
                            if swarm.is_connected(&primary_peer) {
                                if mirror_sync_request.is_none() {
                                    let req_id = swarm.behaviour_mut().ledger.send_request(
                                        &primary_peer,
                                        LedgerRequest::SyncSnapshot {
                                            after_seq: engine.event_count(),
                                        },
                                    );
                                    mirror_sync_request = Some(req_id);
                                }
                            } else {
                                if let Err(e) =
                                    swarm.dial(primary_relay_dial_opts(primary_peer, &primary_addrs))
                                {
                                    warn!(
                                        "[Ledger] 重连主账本中继 {} 失败: {e}",
                                        primary_peer
                                    );
                                }
                            }
                            next_mirror_sync_due = Instant::now() + Duration::from_secs(30);
                        }
                    }
                } else if let Some(engine) = ledger_engine.as_mut() {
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

