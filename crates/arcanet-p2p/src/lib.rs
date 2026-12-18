use anyhow::Result;
use futures::StreamExt;
use libp2p::{
    autonat, dcutr, identify,
    identity::Keypair,
    kad,
    multiaddr::Protocol,
    noise, ping, relay,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId, StreamProtocol, SwarmBuilder,
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};
use tracing::{info, warn};

const PROTO_ID: &str = "/arcanet/id/0.1.0";
const PROTO_KAD: &str = "/arcanet/kad/0.1.0";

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

/// 1. 公网 VPS 引导 + 中继节点行为
#[derive(NetworkBehaviour)]
pub struct RelayBehaviour {
    pub relay: relay::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub kademlia: kad::Behaviour<kad::store::MemoryStore>,
    pub autonat: autonat::Behaviour,
}

pub async fn run_relay_node(keypair: Keypair, port: u16, public_ip: Option<String>) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
    info!("=== ArcaNet Relay/Bootstrap Node ===");
    info!("Local PeerId: {}", local_peer_id);

    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)?
        .with_quic()
        .with_behaviour(|kp| {
            let pid = PeerId::from(kp.public());
            let mut kad_cfg = kad::Config::new(StreamProtocol::new(PROTO_KAD));
            kad_cfg.set_query_timeout(Duration::from_secs(60));
            let kademlia = kad::Behaviour::with_config(pid, kad::store::MemoryStore::new(pid), kad_cfg);

            RelayBehaviour {
                relay: relay::Behaviour::new(pid, Default::default()),
                identify: identify::Behaviour::new(identify::Config::new(PROTO_ID.into(), kp.public())),
                ping: ping::Behaviour::new(ping::Config::new().with_interval(Duration::from_secs(15))),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
            }
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    swarm.behaviour_mut().kademlia.set_mode(Some(kad::Mode::Server));

    // 同时监听 QUIC (UDP) 和 TCP
    swarm.listen_on(format!("/ip4/0.0.0.0/udp/{}/quic-v1", port).parse()?)?;
    swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{}", port).parse()?)?;

    if let Some(ip) = public_ip {
        let quic_ext: Multiaddr = format!("/ip4/{}/udp/{}/quic-v1", ip, port).parse()?;
        let tcp_ext: Multiaddr = format!("/ip4/{}/tcp/{}", ip, port).parse()?;
        swarm.add_external_address(quic_ext.clone());
        swarm.add_external_address(tcp_ext.clone());
        info!("Bootstrap Addr (QUIC): {}/p2p/{}", quic_ext, local_peer_id);
        info!("Bootstrap Addr (TCP):  {}/p2p/{}", tcp_ext, local_peer_id);
    }

    loop {
        match swarm.select_next_some().await {
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on {}/p2p/{}", address, local_peer_id);
            }
            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                info!("[Connected] Peer={} via {:?}", peer_id, endpoint.get_remote_address());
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
}

pub async fn run_peer_node(
    keypair: Keypair,
    port: u16,
    bootstraps: Vec<Multiaddr>,
    dial_peer: Option<PeerId>,
) -> Result<()> {
    let local_peer_id = PeerId::from(keypair.public());
    info!("=== ArcaNet Peer Node ===");
    info!("Local PeerId: {}", local_peer_id);

    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)?
        .with_quic()
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|kp, relay_client| {
            let pid = PeerId::from(kp.public());
            let kad_cfg = kad::Config::new(StreamProtocol::new(PROTO_KAD));
            let kademlia = kad::Behaviour::with_config(pid, kad::store::MemoryStore::new(pid), kad_cfg);

            PeerBehaviour {
                relay_client,
                dcutr: dcutr::Behaviour::new(pid),
                identify: identify::Behaviour::new(identify::Config::new(PROTO_ID.into(), kp.public())),
                ping: ping::Behaviour::new(ping::Config::new().with_interval(Duration::from_secs(15))),
                kademlia,
                autonat: autonat::Behaviour::new(pid, Default::default()),
            }
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    swarm.listen_on(format!("/ip4/0.0.0.0/udp/{}/quic-v1", port).parse()?)?;
    swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{}", port).parse()?)?;

    // 注册引导节点到 Kademlia（地址簿），实际拨号/预约交给下面的重试定时器统一管理
    for addr in &bootstraps {
        if let Some(Protocol::P2p(relay_peer_id)) = addr.iter().last() {
            swarm.behaviour_mut().kademlia.add_address(&relay_peer_id, addr.clone());
        }
    }

    // 中继预约状态：listener_id -> 对应的中继 PeerId；已成功预约的中继集合
    let mut circuit_listeners: HashMap<libp2p::core::transport::ListenerId, PeerId> = HashMap::new();
    let mut reserved_relays: HashSet<PeerId> = HashSet::new();

    // 周期重试（首次 tick 立即触发）：保证拨号失败 / 中继预约丢失后能自动恢复
    let mut retry = tokio::time::interval(Duration::from_secs(15));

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
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Dcutr(event)) => {
                        // 关键日志：看到 Ok(...) 说明两台 PC 已绕过 VPS 完成 UDP 直连打洞
                        info!("[DCUtR Hole-Punching] {:?}", event);
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Ping(ping::Event { peer, result, .. })) => {
                        match result {
                            Ok(rtt) => info!("[Ping] Peer={} RTT={:?}", peer, rtt),
                            Err(e) => warn!("[Ping Failed] Peer={} err={:?}", peer, e),
                        }
                    }
                    SwarmEvent::Behaviour(PeerBehaviourEvent::Autonat(autonat::Event::StatusChanged {
                        old,
                        new,
                    })) => {
                        info!("[AutoNAT] {:?} -> {:?}", old, new);
                    }
                    _ => {}
                }
            }
            _ = retry.tick() => {
                for addr in &bootstraps {
                    let Some(Protocol::P2p(relay_id)) = addr.iter().last() else {
                        continue;
                    };
                    // 1) 未连接则重新拨号
                    if !swarm.is_connected(&relay_id) {
                        warn!("[Retry] 未连接到中继 {}，重新拨号 {}", relay_id, addr);
                        if let Err(e) = swarm.dial(addr.clone()) {
                            warn!("[Retry] 拨号 {} 失败: {}", addr, e);
                        }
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
        }
    }
}
