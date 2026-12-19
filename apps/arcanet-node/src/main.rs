use anyhow::{bail, Context, Result};
use arcanet_p2p::{DownloadOptions, PeerTask, UploadOptions};
use arcanet_storage::{Vault, DEFAULT_QUOTA_BYTES};
use clap::{Parser, ValueEnum};
use libp2p::{Multiaddr, PeerId};
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum NodeMode {
    Relay,
    Peer,
}

#[derive(Parser)]
#[command(
    name = "arcanet-node",
    version,
    about = "ArcaNet Distributed Storage Daemon"
)]
struct Cli {
    /// 运行模式: relay (公网VPS) 或 peer (家用PC)
    #[arg(long, value_enum, default_value_t = NodeMode::Peer)]
    mode: NodeMode,

    /// 监听端口 (同时绑定 UDP/QUIC 和 TCP)
    #[arg(long, default_value_t = 4001)]
    port: u16,

    /// 数据目录 (存放 identity.key、vault 等)
    #[arg(long, default_value = "./arcanet-data")]
    data_dir: PathBuf,

    /// 本地分片仓库配额（字节），默认 5 GiB
    #[arg(long, default_value_t = DEFAULT_QUOTA_BYTES)]
    quota_bytes: u64,

    /// [仅 relay 模式] 声明公网 IP 或域名（IPv6 及域名将以对应 multiaddr 形式通告）
    #[arg(long)]
    public_ip: Option<String>,

    /// [仅 peer 模式] 引导/中继节点 Multiaddr（IP 或 /dns4/<域名>），可多次传入
    #[arg(long)]
    bootstrap: Vec<Multiaddr>,

    /// [仅 peer 模式] M1 测试用：主动拨号的目标 PC PeerId
    #[arg(long)]
    dial_peer: Option<PeerId>,

    /// [仅 peer 模式] 上传文件：编码分片并分发到本机与 --target 节点
    #[arg(long)]
    upload: Option<PathBuf>,

    /// 上传标题（写入 manifest），默认使用文件名
    #[arg(long)]
    title: Option<String>,

    /// 上传作者（写入 manifest）
    #[arg(long, default_value = "")]
    author: String,

    /// manifest 输出路径，默认 <FILE>.manifest.json
    #[arg(long)]
    manifest_out: Option<PathBuf>,

    /// 上传目标存储节点 PeerId，可重复指定；本机始终作为存储节点之一
    #[arg(long = "target")]
    targets: Vec<PeerId>,

    /// [仅 peer 模式] 下载并还原：manifest 文件路径
    #[arg(long)]
    download: Option<PathBuf>,

    /// [仅 peer 模式] 下载还原的输出文件路径
    #[arg(long)]
    output: Option<PathBuf>,

    /// 上传/下载任务结束（成功或失败）后退出进程
    #[arg(long)]
    exit_after_task: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if cli.upload.is_some() && cli.download.is_some() {
        bail!("--upload 与 --download 不能同时指定");
    }
    if cli.mode == NodeMode::Relay && (cli.upload.is_some() || cli.download.is_some()) {
        bail!("--upload / --download 仅支持 --mode peer");
    }
    if cli.download.is_some() && cli.output.is_none() {
        bail!("--download 需要同时指定 --output");
    }
    if cli.download.is_none() && cli.output.is_some() {
        bail!("--output 仅与 --download 一起使用");
    }

    let key_path = cli.data_dir.join("identity.key");
    let keypair = arcanet_p2p::load_or_generate_keypair(&key_path)?;

    let vault_dir = cli.data_dir.join("vault");
    let vault = Arc::new(
        Vault::open(&vault_dir, cli.quota_bytes)
            .with_context(|| format!("初始化本地分片仓库失败: {}", vault_dir.display()))?,
    );

    match cli.mode {
        NodeMode::Relay => {
            arcanet_p2p::run_relay_node(keypair, cli.port, cli.public_ip, vault).await?;
        }
        NodeMode::Peer => {
            let task = if let Some(file) = cli.upload {
                let title = cli.title.unwrap_or_else(|| {
                    file.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("untitled")
                        .to_string()
                });
                Some(PeerTask::Upload(UploadOptions {
                    file,
                    title,
                    author: cli.author,
                    manifest_out: cli.manifest_out,
                    targets: cli.targets,
                }))
            } else if let Some(manifest) = cli.download {
                Some(PeerTask::Download(DownloadOptions {
                    manifest,
                    output: cli.output.expect("validated above"),
                }))
            } else {
                None
            };

            arcanet_p2p::run_peer_node(
                keypair,
                cli.port,
                cli.bootstrap,
                cli.dial_peer,
                vault,
                task,
                cli.exit_after_task,
            )
            .await?;
        }
    }
    Ok(())
}
