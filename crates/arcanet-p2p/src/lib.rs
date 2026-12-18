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
use std::{fs, path::Path, time::Duration};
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

    // 连接引导/中继节点，并向其申请 Circuit Relay 监听地址
    for addr in &bootstraps {
        if let Some(Protocol::P2p(relay_peer_id)) = addr.iter().last() {
            swarm.behaviour_mut().kademlia.add_address(&relay_peer_id, addr.clone());
            swarm.dial(addr.clone())?;

            // 通过该 VPS 申请中继监听，使其他 NAT 节点能找到自己
            let circuit_addr = addr.clone().with(Protocol::P2pCircuit);
            info!("Requesting Relay reservation via {}", circuit_addr);
            swarm.listen_on(circuit_addr)?;
        }
    }

    // 如果指定了目标 PC 的 PeerId，尝试通过第一个中继节点发起连接（将自动触发 DCUtR 打洞）
    if let (Some(target_peer), Some(first_relay)) = (dial_peer, bootstraps.first()) {
        let target_via_relay = first_relay
            .clone()
            .with(Protocol::P2pCircuit)
            .with(Protocol::P2p(target_peer));
        info!("Dialing target peer via relay: {}", target_via_relay);
        swarm.dial(target_via_relay)?;
    }

    loop {
        match swarm.select_next_some().await {
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on {}", address);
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
                // 关键日志：看到 Ok(...) 说明湖北电信两台 PC 已绕过 VPS 完成 UDP 直连打洞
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
}
