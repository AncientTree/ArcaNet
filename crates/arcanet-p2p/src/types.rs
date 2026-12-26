//! Core task options, daemon status snapshots, and protocol timing constants.

use anyhow::Result;
pub use arcanet_import::ImportOptions;
use libp2p::{identity::Keypair, PeerId};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc::UnboundedReceiver;

pub(crate) const PROTO_ID: &str = "/arcanet/id/0.1.0";
pub(crate) const PROTO_KAD: &str = "/arcanet/kad/0.1.0";

/// Relay circuit limits: the libp2p default (128 KiB per circuit) is too small
/// for 2 MiB chunk transfers, so raise both the byte budget and duration.
pub const RELAY_MAX_CIRCUIT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
pub const RELAY_MAX_CIRCUIT_DURATION: Duration = Duration::from_secs(10 * 60);

/// Retry interval for peer network maintenance (M1 behavior).
pub(crate) const NETWORK_RETRY_INTERVAL: Duration = Duration::from_secs(15);
/// Daemon heartbeat interval used to detect suspend/resume time jumps.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// A positive wall-clock gap above this threshold triggers relay recovery.
pub(crate) const SLEEP_WAKE_GAP_THRESHOLD: Duration = Duration::from_secs(25);

/// Returns the positive wall-clock gap when it exceeds the suspend threshold.
/// Clock rollback (`Err`) returns `None` so callers only reset their baseline.
pub(crate) fn sleep_wake_gap(last: SystemTime, now: SystemTime) -> Option<Duration> {
    now.duration_since(last)
        .ok()
        .filter(|elapsed| *elapsed > SLEEP_WAKE_GAP_THRESHOLD)
}
/// Task state machine tick.
pub(crate) const TASK_TICK: Duration = Duration::from_secs(2);
/// Maximum send attempts per chunk before an upload fails.
pub(crate) const MAX_ATTEMPTS: u32 = 30;
/// Maximum concurrent outbound chunk fetches during download.
pub(crate) const MAX_INFLIGHT_FETCH: usize = 16;
/// Abort a download if no new chunk has been collected for this long.
pub(crate) const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Retry manifest requests to a peer after this long.
pub(crate) const MANIFEST_REQUEST_RETRY: Duration = Duration::from_secs(5);
/// Abort MD5 manifest resolution when no provider answers in this window.
pub(crate) const MANIFEST_RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Repeat DHT provider lookup while resolving a manifest.
pub(crate) const MANIFEST_PROVIDER_RETRY: Duration = Duration::from_secs(10);
/// One-shot upload/rebalance tasks give up waiting for peers after this long.
pub(crate) const ONE_SHOT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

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

pub(crate) fn task_label(task: &PeerTask) -> String {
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

pub(crate) fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

pub(crate) fn default_manifest_path(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", file.display()))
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

