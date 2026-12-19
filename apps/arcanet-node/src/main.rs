use anyhow::Result;
use clap::{Parser, ValueEnum};
use libp2p::{Multiaddr, PeerId};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum NodeMode {
    Relay,
    Peer,
}

#[derive(Parser)]
#[command(name = "arcanet-node", version, about = "ArcaNet Distributed Storage Daemon")]
struct Cli {
    /// 运行模式: relay (公网VPS) 或 peer (家用PC)
    #[arg(long, value_enum, default_value_t = NodeMode::Peer)]
    mode: NodeMode,

    /// 监听端口 (同时绑定 UDP/QUIC 和 TCP)
    #[arg(long, default_value_t = 4001)]
    port: u16,

    /// 数据目录 (存放 identity.key 等)
    #[arg(long, default_value = "./arcanet-data")]
    data_dir: PathBuf,

    /// [仅 relay 模式] 声明公网 IP
    #[arg(long)]
    public_ip: Option<String>,

    /// [仅 peer 模式] 引导/中继节点 Multiaddr，可多次传入
    #[arg(long)]
    bootstrap: Vec<Multiaddr>,

    /// [仅 peer 模式] M1 测试用：主动拨号的目标 PC PeerId
    #[arg(long)]
    dial_peer: Option<PeerId>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let cli = Cli::parse();
    let key_path = cli.data_dir.join("identity.key");
    let keypair = arcanet_p2p::load_or_generate_keypair(&key_path)?;

    match cli.mode {
        NodeMode::Relay => {
            arcanet_p2p::run_relay_node(keypair, cli.port, cli.public_ip).await?;
        }
        NodeMode::Peer => {
            arcanet_p2p::run_peer_node(keypair, cli.port, cli.bootstrap, cli.dial_peer).await?;
        }
    }
    Ok(())
}
