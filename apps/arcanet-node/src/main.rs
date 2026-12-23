mod migrate;

use anyhow::{bail, Context, Result};
use arcanet_config::{Config, NodeMode};
use arcanet_core::ManifestEnvelope;
use arcanet_import as import;
use arcanet_p2p::{
    DownloadByMd5Options, DownloadOptions, ManifestPaths, PeerTask, ProbeOptions, RebalanceOptions,
    UploadOptions,
};
use arcanet_storage::{inspect_vault_readonly, Vault};
use clap::{Args, Parser, Subcommand};
use libp2p::{Multiaddr, PeerId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "arcanet-node",
    version,
    about = "ArcaNet Distributed Storage Daemon"
)]
struct Cli {
    /// 配置文件路径（默认：系统配置目录下的 config.toml）
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 启动节点守护进程（读取 config，可被命令行参数临时覆盖）
    Run(RunArgs),
    /// 编码并上传文件分发到存储节点，完成后退出
    Upload(UploadArgs),
    /// 按 manifest 下载并还原文件，完成后退出
    Download(DownloadArgs),
    /// 按 md5 / aacid / book_id 在本地 manifest 库中精确查询
    Lookup(LookupArgs),
    /// 列出本地 manifest 库中的书籍（标题、作者、大小、md5、book_id）
    List(ListArgs),
    /// 将本地分片按 4 节点分散放置重新分配到网络（本地只保留 1/4）
    Rebalance(RebalanceArgs),
    /// 连接引导/中继节点并输出在线状态 JSON（供 Dashboard 使用），完成后退出
    Probe(ProbeArgs),
    /// 输出本机诊断信息（不含私钥），供测试报告/导出日志使用
    Diagnostics(DiagnosticsArgs),
    /// 仅启动本地 HTTP/SSE API（供 GUI 使用；run 模式也会自动启动）
    Api(ApiArgs),
    /// 导入 ATor / Anna's Archive 数据包到本地规范存储（确定性去重）
    Import(ImportArgs),
    /// 迁移数据目录到新位置并更新 config.toml（请先停止正在运行的节点/桌面端）
    Migrate(MigrateArgs),
    /// 查看或修改 config.toml
    Config(ConfigArgs),
}

#[derive(Args, Default, Clone)]
struct Overrides {
    /// 覆盖 data_dir（默认取 config.identity.data_dir）
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// 覆盖监听端口
    #[arg(long)]
    port: Option<u16>,
    /// 覆盖本地分片仓库配额（字节）
    #[arg(long)]
    quota_bytes: Option<u64>,
    /// 覆盖 relay 模式的公网 IP / IPv6 / 域名
    #[arg(long)]
    public_ip: Option<String>,
    /// 覆盖引导/中继地址（可重复；不传则用 config.network.bootstraps）
    #[arg(long)]
    bootstrap: Vec<Multiaddr>,
    /// 覆盖经中继主动拨号的目标节点
    #[arg(long)]
    dial_peer: Option<PeerId>,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct UploadArgs {
    /// 待上传文件
    file: PathBuf,
    /// 写入 manifest 的标题，默认使用文件名
    #[arg(long)]
    title: Option<String>,
    /// 写入 manifest 的作者
    #[arg(long, default_value = "")]
    author: String,
    /// 额外写出 manifest 的路径（同时总会保存到 <data_dir>/manifests/<book_id>.json）
    #[arg(long)]
    manifest_out: Option<PathBuf>,
    /// 覆盖 config.tasks.upload_targets 的存储节点 PeerId，可重复
    #[arg(long = "target")]
    targets: Vec<PeerId>,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct DownloadArgs {
    /// manifest 文件路径，或 `md5:<32hex>` 通过 DHT 自动获取加密 Manifest
    manifest: PathBuf,
    /// 还原输出文件路径；若为已存在目录则自动生成文件名并选择正确后缀（pdf/epub/djvu 等）
    #[arg(long)]
    output: PathBuf,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct LookupArgs {
    /// md5:<32hex> | aacid:<...> | duxiu:<ssid> | book:<64hex 或 ≥8 位前缀>（也可直接传完整 md5/book_id）
    query: String,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct ListArgs {
    /// 仅列出标题为空或以 aacid__ 开头的条目（可用于找出待回填的书）
    #[arg(long)]
    missing_title: bool,
    /// 输出 JSON Lines（每行一个对象）
    #[arg(long)]
    json: bool,
    /// 按标题/作者/md5/book_id 子串过滤（忽略大小写）
    #[arg(long)]
    filter: Option<String>,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct RebalanceArgs {
    /// 只统计可推送分片与预计释放空间，不写入/删除
    #[arg(long)]
    dry_run: bool,
    /// 最多处理多少个 manifest（便于测试）
    #[arg(long)]
    limit: Option<usize>,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct ProbeArgs {
    /// 等待/观察引导与中继连接的时间（秒）
    #[arg(long, default_value_t = 5)]
    wait: u64,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct DiagnosticsArgs {
    /// 将 JSON 写入文件（默认打印到 stdout）
    #[arg(long)]
    output: Option<PathBuf>,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct ApiArgs {
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct ConfigArgs {
    #[command(subcommand)]
    action: ConfigAction,
}

#[derive(Args)]
struct ImportArgs {
    /// 数据包目录或单个文件（自动忽略 .torrent / .tmp / .xltd）
    path: PathBuf,
    /// AAC 元数据文件或目录（可重复）：自动识别 upload_files / upload_records / duxiu_records，
    /// 支持 .jsonl 与 .jsonl.seekable.zst，用于恢复真实标题/作者/原始路径并校验 md5
    #[arg(long)]
    metadata: Vec<PathBuf>,
    /// 单文件最大导入字节数，超过跳过（当前整文件内存编码限制）
    #[arg(long, default_value_t = 32 * 1024 * 1024)]
    max_file_size: u64,
    /// 最多处理多少个文件（便于测试）
    #[arg(long)]
    limit: Option<usize>,
    /// 只演练统计，不写入 vault / manifests
    #[arg(long)]
    dry_run: bool,
    /// 导入后立即连接网络执行 rebalance，把分片按节点分散（本地只保留 1/4）
    #[arg(long)]
    share: bool,
    /// 可选 md5 缓存 TSV（md5\\tsize\\tfilename）：已缓存且大小一致的文件跳过首次 md5 读取
    #[arg(long)]
    md5_cache: Option<PathBuf>,
    #[command(flatten)]
    overrides: Overrides,
}

#[derive(Args)]
struct MigrateArgs {
    /// 目标数据目录（例如 H:\\ArcaNet\\arcanet-data）
    #[arg(long)]
    to: PathBuf,
    /// 覆盖源数据目录（默认使用 config.identity.data_dir）
    #[arg(long)]
    from: Option<PathBuf>,
    /// 迁移完成后保留源目录（默认校验成功后删除源目录）
    #[arg(long)]
    keep_source: bool,
    /// 只统计源目录大小，不复制、不修改配置
    #[arg(long)]
    dry_run: bool,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// 生成默认配置文件（已存在时需 --force）
    Init {
        #[arg(long)]
        force: bool,
    },
    /// 打印配置文件路径
    Path,
    /// 显示当前配置
    Show,
    /// 读取配置项，如 identity.data_dir
    Get { key: String },
    /// 设置配置项，如 network.bootstraps '["..."]'
    Set { key: String, value: String },
}

fn parse_optional_peer(value: &str, field: &str) -> Result<Option<PeerId>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        let peer = trimmed
            .parse::<PeerId>()
            .with_context(|| format!("config 中的 {field} 不是合法 PeerId: {trimmed}"))?;
        Ok(Some(peer))
    }
}

fn parse_peer_list(values: &[String], field: &str) -> Result<Vec<PeerId>> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let peer = trimmed
            .parse::<PeerId>()
            .with_context(|| format!("config 中的 {field} 包含非法 PeerId: {trimmed}"))?;
        out.push(peer);
    }
    Ok(out)
}

fn parse_bootstraps(values: &[String]) -> Result<Vec<Multiaddr>> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let addr = trimmed.parse::<Multiaddr>().with_context(|| {
            format!("config 中的 network.bootstraps 包含非法 Multiaddr: {trimmed}")
        })?;
        out.push(addr);
    }
    Ok(out)
}

struct EffectiveNetwork {
    data_dir: PathBuf,
    port: u16,
    quota_bytes: u64,
    public_ip: Option<String>,
    bootstraps: Vec<Multiaddr>,
    dial_peer: Option<PeerId>,
    manifest_dir: PathBuf,
    mode: NodeMode,
}

fn resolve_network(config: &Config, overrides: &Overrides) -> Result<EffectiveNetwork> {
    let data_dir = overrides
        .data_dir
        .clone()
        .unwrap_or_else(|| config.identity.data_dir.clone());
    let port = overrides.port.unwrap_or(config.network.port);
    let quota_bytes = overrides.quota_bytes.unwrap_or(config.network.quota_bytes);
    let public_ip = overrides.public_ip.clone().or_else(|| {
        let v = config.network.public_ip.trim();
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    });
    let bootstraps = if !overrides.bootstrap.is_empty() {
        overrides.bootstrap.clone()
    } else {
        parse_bootstraps(&config.network.bootstraps)?
    };
    let dial_peer = match overrides.dial_peer {
        Some(peer) => Some(peer),
        None => parse_optional_peer(&config.network.dial_peer, "network.dial_peer")?,
    };
    let manifest_dir = if config.tasks.manifest_dir.is_absolute() {
        config.tasks.manifest_dir.clone()
    } else {
        data_dir.join(&config.tasks.manifest_dir)
    };
    Ok(EffectiveNetwork {
        data_dir,
        port,
        quota_bytes,
        public_ip,
        bootstraps,
        dial_peer,
        manifest_dir,
        mode: config.network.mode,
    })
}

fn init_tracing(config: &Config) {
    let fallback = EnvFilter::new(if config.log.level.trim().is_empty() {
        "info".to_string()
    } else {
        config.log.level.clone()
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or(fallback))
        .try_init();
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

/// When started by the desktop GUI (`ARCANET_PARENT_PID` set), exit together
/// with the GUI process even if the GUI crashes or is force-killed (where
/// Drop/on_app_quit cannot run). CLI-started nodes have no such env var and
/// are unaffected.
fn install_parent_watchdog() {
    let Some(raw) = std::env::var_os("ARCANET_PARENT_PID") else {
        return;
    };
    let Ok(pid_text) = raw.into_string() else {
        return;
    };
    let Ok(pid) = pid_text.trim().parse::<u32>() else {
        return;
    };
    if pid == 0 || pid == std::process::id() {
        return;
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
        };
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return;
        }
        let handle = handle as usize;
        std::thread::spawn(move || {
            let handle = handle as *mut std::ffi::c_void;
            unsafe {
                WaitForSingleObject(handle, INFINITE);
                CloseHandle(handle);
            }
            tracing::warn!("[ParentWatchdog] GUI 主进程已退出，停止托管节点");
            std::process::exit(0);
        });
    }

    #[cfg(unix)]
    {
        // Direct child of the GUI: when the GUI dies, the OS reparents us.
        let initial_parent = unsafe { libc::getppid() };
        if initial_parent > 1 {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if unsafe { libc::getppid() } != initial_parent {
                    tracing::warn!("[ParentWatchdog] GUI 主进程已退出，停止托管节点");
                    std::process::exit(0);
                }
            });
        }
    }
}

fn handle_config_command(config_path_arg: Option<&Path>, args: ConfigArgs) -> Result<()> {
    let (mut config, path) = Config::load(config_path_arg)?;
    match args.action {
        ConfigAction::Init { force } => {
            if path.exists() && !force {
                bail!("配置文件已存在: {}（如需覆盖请加 --force）", path.display());
            }
            config.save(&path)?;
            println!("已生成配置文件: {}", path.display());
        }
        ConfigAction::Path => {
            println!("{}", path.display());
        }
        ConfigAction::Show => {
            let text = toml::to_string_pretty(&config)?;
            print!("{text}");
        }
        ConfigAction::Get { key } => {
            println!("{}", config.get(&key)?);
        }
        ConfigAction::Set { key, value } => {
            config.set(&key, &value)?;
            config.save(&path)?;
            println!("已更新 {key} = {}", config.get(&key)?);
            println!("配置文件: {}", path.display());
        }
    }
    Ok(())
}

fn basename_of_path(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn display_original_filename(envelope: &ManifestEnvelope) -> String {
    if let Some(name) = envelope
        .metadata
        .original_filename
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return name.trim().to_string();
    }
    if let Some(name) = envelope
        .metadata
        .sources
        .iter()
        .find_map(|s| s.filepath.as_deref().and_then(basename_of_path))
    {
        return name;
    }
    let title = envelope.metadata.title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    format!(
        "{}.{}",
        &envelope.core.book_id[..envelope.core.book_id.len().min(12)],
        envelope.metadata.format.as_deref().unwrap_or("bin")
    )
}

#[derive(Debug)]
struct ListEntry {
    original_filename: String,
    format: String,
    title: String,
    author: String,
    size: u64,
    md5: String,
    duxiu_ssid: String,
    book_id: String,
    manifest_id: String,
    file: String,
}

fn list_local(manifest_dir: &Path, args: &ListArgs) -> Result<()> {
    if !manifest_dir.is_dir() {
        bail!(
            "本地 manifest 目录不存在: {}（先执行一次 upload / import 或设置 tasks.manifest_dir）",
            manifest_dir.display()
        );
    }
    let filter = args.filter.as_ref().map(|s| s.to_lowercase());
    let mut entries: Vec<ListEntry> = Vec::new();
    for entry in std::fs::read_dir(manifest_dir)
        .with_context(|| format!("读取 manifest 目录失败: {}", manifest_dir.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let envelope = match ManifestEnvelope::from_json(&json) {
            Ok(env) => env,
            Err(_) => continue,
        };
        let original_filename = display_original_filename(&envelope);
        let format = envelope.metadata.format.clone().unwrap_or_default();
        let title = envelope.metadata.title.trim().to_string();
        let author = envelope.metadata.author.trim().to_string();
        if args.missing_title && !(title.is_empty() || title.starts_with("aacid__")) {
            continue;
        }
        let md5 = envelope.metadata.md5.unwrap_or_default();
        let duxiu_ssid = envelope.metadata.duxiu_ssid.clone().unwrap_or_default();
        if let Some(f) = &filter {
            let haystack = format!(
                "{}\n{}\n{}\n{}\n{}\n{}\n{}",
                original_filename, format, title, author, md5, duxiu_ssid, envelope.core.book_id
            )
            .to_lowercase();
            if !haystack.contains(f) {
                continue;
            }
        }
        entries.push(ListEntry {
            original_filename,
            format,
            title,
            author,
            size: envelope.core.original_size,
            md5,
            duxiu_ssid,
            book_id: envelope.core.book_id,
            manifest_id: envelope.manifest_id,
            file: path.display().to_string(),
        });
    }
    entries.sort_by(|a, b| {
        a.original_filename
            .to_lowercase()
            .cmp(&b.original_filename.to_lowercase())
            .then_with(|| a.book_id.cmp(&b.book_id))
    });
    for e in &entries {
        if args.json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "original_filename": e.original_filename,
                    "format": if e.format.is_empty() { serde_json::Value::Null } else { serde_json::json!(e.format) },
                    "title": e.title,
                    "author": e.author,
                    "size": e.size,
                    "md5": e.md5,
                    "duxiu_ssid": if e.duxiu_ssid.is_empty() { serde_json::Value::Null } else { serde_json::json!(e.duxiu_ssid) },
                    "book_id": e.book_id,
                    "manifest_id": e.manifest_id,
                    "file": e.file,
                }))?
            );
        } else {
            let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                clean(&e.title),
                clean(&e.author),
                e.size,
                e.md5,
                e.book_id,
                clean(&e.duxiu_ssid),
                clean(&e.original_filename),
                clean(&e.format)
            );
        }
    }
    eprintln!("共 {} 条", entries.len());
    Ok(())
}

fn diagnostics(
    config: &Config,
    config_path: &Path,
    net: &EffectiveNetwork,
    output: Option<&Path>,
) -> Result<()> {
    let peer_id = std::fs::read(net.data_dir.join("identity.key"))
        .ok()
        .and_then(|bytes| libp2p::identity::Keypair::from_protobuf_encoding(&bytes).ok())
        .map(|kp| PeerId::from(kp.public()).to_string());
    let vault_root = net.data_dir.join("vault");
    let (vault_exists, chunk_count, usage_bytes, quota_bytes) = if vault_root.is_dir() {
        let stats = inspect_vault_readonly(&vault_root)?;
        (true, stats.chunk_count, stats.usage_bytes, net.quota_bytes)
    } else {
        (false, 0, 0, net.quota_bytes)
    };
    let manifest_count = if net.manifest_dir.is_dir() {
        std::fs::read_dir(&net.manifest_dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
            .count()
    } else {
        0
    };
    let info = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "config_path": config_path.display().to_string(),
        "mode": net.mode.to_string(),
        "data_dir": net.data_dir.display().to_string(),
        "manifest_dir": net.manifest_dir.display().to_string(),
        "peer_id": peer_id,
        "vault": {
            "exists": vault_exists,
            "chunk_count": chunk_count,
            "usage_bytes": usage_bytes,
            "quota_bytes": quota_bytes,
        },
        "manifest_count": manifest_count,
        "bootstrap_count": net.bootstraps.len(),
        "ui_language": config.ui.language,
        "volunteer": {
            "display_name": config.volunteer.display_name,
            "consent_attribution": config.volunteer.consent_attribution,
        },
    });
    let text = serde_json::to_string_pretty(&info)?;
    if let Some(path) = output {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(path, text)?;
        eprintln!("诊断信息已写入 {}", path.display());
    } else {
        println!("{text}");
    }
    Ok(())
}

fn lookup_local(manifest_dir: &Path, query: &str) -> Result<()> {
    let (kind, value) = if let Some(rest) = query.strip_prefix("md5:") {
        ("md5", rest.trim().to_ascii_lowercase())
    } else if let Some(rest) = query.strip_prefix("aacid:") {
        ("aacid", rest.trim().to_string())
    } else if let Some(rest) = query.strip_prefix("duxiu:") {
        let v = rest.trim();
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            bail!("duxiu 查询需要纯数字 SS 号，收到: {v}");
        }
        ("duxiu", v.to_string())
    } else if let Some(rest) = query.strip_prefix("book:") {
        let v = rest.trim().to_ascii_lowercase();
        if v.len() < 8 || v.len() > 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("book 查询需要 8~64 位十六进制前缀或完整 book_id，收到: {v}");
        }
        ("book", v)
    } else {
        let q = query.trim();
        if q.len() == 32 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
            ("md5", q.to_ascii_lowercase())
        } else if q.len() == 64 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
            ("book", q.to_ascii_lowercase())
        } else if (8..64).contains(&q.len()) && q.bytes().all(|b| b.is_ascii_hexdigit()) {
            // Short book_id prefix (as printed in import logs).
            ("book", q.to_ascii_lowercase())
        } else {
            bail!(
                "无法识别的查询 '{}'，请使用 md5:<32hex> / aacid:<...> / duxiu:<ssid> / book:<64hex 或前缀>",
                query
            );
        }
    };

    if !manifest_dir.is_dir() {
        bail!(
            "本地 manifest 目录不存在: {}（先执行一次 upload 或设置 tasks.manifest_dir）",
            manifest_dir.display()
        );
    }

    let mut matches = 0usize;
    for entry in std::fs::read_dir(manifest_dir)
        .with_context(|| format!("读取 manifest 目录失败: {}", manifest_dir.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let envelope = match ManifestEnvelope::from_json(&json) {
            Ok(env) => env,
            Err(_) => continue,
        };
        let hit = match kind {
            "md5" => {
                envelope.metadata.md5.as_deref() == Some(value.as_str())
                    || envelope
                        .metadata
                        .sources
                        .iter()
                        .any(|s| s.md5.as_deref() == Some(value.as_str()))
            }
            "aacid" => envelope
                .metadata
                .sources
                .iter()
                .any(|s| s.aacid.as_deref() == Some(value.as_str())),
            "duxiu" => envelope.metadata.duxiu_ssid.as_deref() == Some(value.as_str()),
            "book" => envelope.core.book_id.starts_with(&value),
            _ => false,
        };
        if hit {
            matches += 1;
            println!(
                "book_id={} manifest_id={} size={} filename={:?} format={:?} title={:?} author={:?} md5={} duxiu_ssid={} file={}",
                envelope.core.book_id,
                envelope.manifest_id,
                envelope.core.original_size,
                display_original_filename(&envelope),
                envelope.metadata.format.as_deref().unwrap_or(""),
                envelope.metadata.title,
                envelope.metadata.author,
                envelope.metadata.md5.as_deref().unwrap_or(""),
                envelope.metadata.duxiu_ssid.as_deref().unwrap_or(""),
                path.display()
            );
        }
    }
    if matches > 1 {
        println!("共匹配 {matches} 条，可提供更长的 book_id 前缀以缩小范围");
    }
    if matches == 0 {
        bail!(
            "未在本地 manifest 库（{}）中找到 {}:{} 对应的条目",
            manifest_dir.display(),
            kind,
            short_id(&value)
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_arg = cli.config.clone();

    match cli.command {
        Command::Config(args) => handle_config_command(config_arg.as_deref(), args),
        Command::Migrate(args) => {
            let (mut config, config_path) = Config::load(config_arg.as_deref())?;
            migrate::run_migrate(
                &mut config,
                &config_path,
                &migrate::MigrateOptions {
                    from: args.from,
                    to: args.to,
                    keep_source: args.keep_source,
                    dry_run: args.dry_run,
                },
            )
        }
        command => {
            let (config, config_path) = Config::load(config_arg.as_deref())?;
            init_tracing(&config);
            run_command(command, &config, &config_path).await
        }
    }
}

async fn run_command(command: Command, config: &Config, config_path: &Path) -> Result<()> {
    install_parent_watchdog();
    match command {
        Command::Config(_) | Command::Migrate(_) => unreachable!("handled by caller"),
        Command::Lookup(args) => {
            let net = resolve_network(config, &args.overrides)?;
            lookup_local(&net.manifest_dir, &args.query)?;
        }
        Command::List(args) => {
            let net = resolve_network(config, &args.overrides)?;
            list_local(&net.manifest_dir, &args)?;
        }
        Command::Diagnostics(args) => {
            let net = resolve_network(config, &args.overrides)?;
            diagnostics(config, config_path, &net, args.output.as_deref())?;
        }
        Command::Rebalance(args) => {
            let net = resolve_network(config, &args.overrides)?;
            if net.mode != NodeMode::Peer {
                bail!("rebalance 仅支持 peer 模式（请在 config 中设置 network.mode = \"peer\"）");
            }
            let keypair =
                arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
            let vault = Arc::new(
                Vault::open(net.data_dir.join("vault"), net.quota_bytes).with_context(|| {
                    format!("初始化本地分片仓库失败: {}", net.data_dir.display())
                })?,
            );
            let manifest_paths = ManifestPaths {
                store_dir: net.data_dir.join("manifest_blobs"),
                manifests_dir: net.manifest_dir.clone(),
            };
            let task = PeerTask::Rebalance(RebalanceOptions {
                manifests_dir: net.manifest_dir,
                dry_run: args.dry_run,
                limit: args.limit,
            });
            arcanet_p2p::run_peer_node(
                keypair,
                net.port,
                net.bootstraps,
                net.dial_peer,
                vault,
                manifest_paths,
                arcanet_p2p::PeerRunMode::OneShot(task),
            )
            .await?;
        }
        Command::Api(_) => {
            arcanet_api::serve(config_path.to_path_buf()).await?;
        }
        Command::Probe(args) => {
            let net = resolve_network(config, &args.overrides)?;
            if net.mode != NodeMode::Peer {
                bail!("probe 仅支持 peer 模式（请在 config 中设置 network.mode = \"peer\"）");
            }
            // Probe must use the same identity.key as the normal node. If that node
            // is already running on the configured port, skip probing instead of
            // opening a second connection with the same PeerId.
            let tcp_busy = std::net::TcpListener::bind(("0.0.0.0", net.port)).is_err();
            let udp_busy = std::net::UdpSocket::bind(("0.0.0.0", net.port)).is_err();
            if tcp_busy || udp_busy {
                println!(
                    "{}",
                    serde_json::json!({"skipped": "port_in_use", "port": net.port})
                );
                return Ok(());
            }
            let probe_dir =
                std::env::temp_dir().join(format!("arcanet-probe-{}", std::process::id()));
            let vault = Arc::new(Vault::open(probe_dir.join("vault"), 1024 * 1024)?);
            let manifest_paths = ManifestPaths {
                store_dir: probe_dir.join("manifest_blobs"),
                manifests_dir: probe_dir.join("manifests"),
            };
            let keypair =
                arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
            let task = PeerTask::Probe(ProbeOptions {
                wait_secs: args.wait,
            });
            let result = arcanet_p2p::run_peer_node(
                keypair,
                0,
                net.bootstraps,
                None,
                vault,
                manifest_paths,
                arcanet_p2p::PeerRunMode::OneShot(task),
            )
            .await;
            let _ = std::fs::remove_dir_all(&probe_dir);
            result?;
        }
        Command::Import(args) => {
            let net = resolve_network(config, &args.overrides)?;
            let vault = Arc::new(
                Vault::open(net.data_dir.join("vault"), net.quota_bytes).with_context(|| {
                    format!("初始化本地分片仓库失败: {}", net.data_dir.display())
                })?,
            );
            import::run_import(
                &net.manifest_dir,
                &vault,
                import::ImportOptions {
                    path: args.path,
                    metadata: args.metadata,
                    max_file_size: args.max_file_size,
                    limit: args.limit,
                    dry_run: args.dry_run,
                    md5_cache: args.md5_cache,
                },
            )?;
            if args.share && !args.dry_run {
                if net.mode != NodeMode::Peer {
                    bail!("import --share 仅支持 peer 模式");
                }
                let keypair =
                    arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
                let manifest_paths = ManifestPaths {
                    store_dir: net.data_dir.join("manifest_blobs"),
                    manifests_dir: net.manifest_dir.clone(),
                };
                let task = PeerTask::Rebalance(RebalanceOptions {
                    manifests_dir: net.manifest_dir,
                    dry_run: false,
                    limit: None,
                });
                arcanet_p2p::run_peer_node(
                    keypair,
                    net.port,
                    net.bootstraps,
                    net.dial_peer,
                    vault,
                    manifest_paths,
                    arcanet_p2p::PeerRunMode::OneShot(task),
                )
                .await?;
            }
        }
        Command::Run(args) => {
            let net = resolve_network(config, &args.overrides)?;
            tracing::info!("配置: {}", config_path.display());
            let keypair =
                arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
            match net.mode {
                NodeMode::Relay => {
                    // Relay mode never opens Vault/manifest storage; its disk only
                    // holds identity.key and seen_peers.json.
                    arcanet_p2p::run_relay_node(
                        keypair,
                        net.port,
                        net.public_ip,
                        net.data_dir.clone(),
                    )
                    .await?;
                }
                NodeMode::Peer => {
                    let vault = Arc::new(
                        Vault::open(net.data_dir.join("vault"), net.quota_bytes).with_context(
                            || format!("初始化本地分片仓库失败: {}", net.data_dir.display()),
                        )?,
                    );
                    let manifest_paths = ManifestPaths {
                        store_dir: net.data_dir.join("manifest_blobs"),
                        manifests_dir: net.manifest_dir.clone(),
                    };
                    let (task_tx, task_rx) = tokio::sync::mpsc::unbounded_channel();
                    let status = Arc::new(std::sync::Mutex::new(arcanet_p2p::DaemonStatus {
                        running: true,
                        peer_id: PeerId::from(keypair.public()).to_string(),
                        vault_chunk_count: vault.chunk_count().ok(),
                        vault_usage_bytes: vault.usage_bytes().ok(),
                        ..Default::default()
                    }));
                    arcanet_api::spawn_with_control(
                        config_path.to_path_buf(),
                        arcanet_api::DaemonControl {
                            status: status.clone(),
                            task_tx,
                        },
                    );
                    arcanet_p2p::run_peer_node(
                        keypair,
                        net.port,
                        net.bootstraps,
                        net.dial_peer,
                        vault,
                        manifest_paths,
                        arcanet_p2p::PeerRunMode::Daemon(arcanet_p2p::PeerControl {
                            task_rx,
                            status,
                        }),
                    )
                    .await?;
                }
            }
        }
        Command::Upload(args) => {
            let net = resolve_network(config, &args.overrides)?;
            if net.mode != NodeMode::Peer {
                bail!("upload 仅支持 peer 模式（请在 config 中设置 network.mode = \"peer\"）");
            }
            let title = args.title.unwrap_or_else(|| {
                args.file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("untitled")
                    .to_string()
            });
            let targets = if !args.targets.is_empty() {
                args.targets.clone()
            } else {
                parse_peer_list(&config.tasks.upload_targets, "tasks.upload_targets")?
            };
            let keypair =
                arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
            let vault = Arc::new(
                Vault::open(net.data_dir.join("vault"), net.quota_bytes).with_context(|| {
                    format!("初始化本地分片仓库失败: {}", net.data_dir.display())
                })?,
            );
            let manifest_paths = ManifestPaths {
                store_dir: net.data_dir.join("manifest_blobs"),
                manifests_dir: net.manifest_dir.clone(),
            };
            let task = PeerTask::Upload(UploadOptions {
                file: args.file,
                title,
                author: args.author,
                manifest_out: args.manifest_out,
                manifest_store_dir: Some(net.manifest_dir),
                targets,
                local_only: false,
            });
            arcanet_p2p::run_peer_node(
                keypair,
                net.port,
                net.bootstraps,
                net.dial_peer,
                vault,
                manifest_paths,
                arcanet_p2p::PeerRunMode::OneShot(task),
            )
            .await?;
        }
        Command::Download(args) => {
            let net = resolve_network(config, &args.overrides)?;
            if net.mode != NodeMode::Peer {
                bail!("download 仅支持 peer 模式（请在 config 中设置 network.mode = \"peer\"）");
            }
            let keypair =
                arcanet_p2p::load_or_generate_keypair(&net.data_dir.join("identity.key"))?;
            let vault = Arc::new(
                Vault::open(net.data_dir.join("vault"), net.quota_bytes).with_context(|| {
                    format!("初始化本地分片仓库失败: {}", net.data_dir.display())
                })?,
            );
            let manifest_paths = ManifestPaths {
                store_dir: net.data_dir.join("manifest_blobs"),
                manifests_dir: net.manifest_dir.clone(),
            };
            let raw = args.manifest.to_string_lossy().trim().to_string();
            let alias_hex = raw
                .strip_prefix("md5:")
                .or_else(|| raw.strip_prefix("MD5:"))
                .map(str::to_string)
                .or_else(|| {
                    if raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                        Some(raw.clone())
                    } else {
                        None
                    }
                });
            let task = if let Some(hex) = alias_hex {
                let md5 = arcanet_core::normalize_md5(&hex)
                    .with_context(|| format!("非法 md5 别名: {raw}"))?;
                PeerTask::DownloadByMd5(DownloadByMd5Options {
                    md5,
                    output: args.output,
                })
            } else {
                PeerTask::Download(DownloadOptions {
                    manifest: args.manifest,
                    output: args.output,
                })
            };
            arcanet_p2p::run_peer_node(
                keypair,
                net.port,
                net.bootstraps,
                net.dial_peer,
                vault,
                manifest_paths,
                arcanet_p2p::PeerRunMode::OneShot(task),
            )
            .await?;
        }
    }
    Ok(())
}
