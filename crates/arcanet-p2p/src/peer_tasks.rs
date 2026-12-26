//! State machines for peer upload, download, MD5 resolution, rebalance, import and probe tasks.

use crate::chunk::{ChunkProtocolRequest, ChunkProtocolResponse};
use crate::download_output::{find_local_manifest_by_md5, resolve_download_output, write_manifest_file};
use crate::ledger_protocol::{self, DownloadTicket, LedgerRequest};
use crate::ledger_sync::{flush_ledger_import_claims, select_ledger_relay};
use crate::manifest_store::ManifestStore;
use crate::peer::{
    announce_chunk, announce_manifest, prepare_local_manifest_providers, response_summary,
    stop_announce_chunk, PeerBehaviour,
};
use crate::placement;
use crate::types::{
    default_manifest_path, short_id, DaemonStatus, DownloadByMd5Options, DownloadOptions,
    ImportTaskOptions, PeerTask, RebalanceOptions, UploadOptions, DOWNLOAD_STALL_TIMEOUT,
    MANIFEST_PROVIDER_RETRY, MANIFEST_REQUEST_RETRY, MANIFEST_RESOLVE_TIMEOUT, MAX_ATTEMPTS,
    MAX_INFLIGHT_FETCH, ONE_SHOT_WAIT_TIMEOUT,
};
use anyhow::{bail, Context, Result};
use arcanet_core::{
    chunk_id_of, decode_book, encode_book, lookup_key_hex_for_md5, md5_hex, normalize_md5,
    open_manifest_blob, seal_manifest_blob, BookMetadata, Chunk, ChunkRequest, CoreManifest,
    EncodedBook, ManifestEnvelope, PaymentProvider, ZeroCostPaymentProvider,
};
use arcanet_storage::Vault;
use libp2p::{
    identity::Keypair,
    kad,
    multiaddr::Protocol,
    request_response::{self, OutboundRequestId},
    swarm::{dial_opts::DialOpts, Swarm},
    Multiaddr, PeerId,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{debug, info, warn};

pub(crate) struct PendingPut {
    pub(crate) peer: PeerId,
    pub(crate) attempts: u32,
    pub(crate) in_flight: bool,
}

pub(crate) struct UploadSending {
    pub(crate) opts: UploadOptions,
    pub(crate) manifest: CoreManifest,
    pub(crate) metadata: BookMetadata,
    pub(crate) chunks: Vec<Chunk>,
    pub(crate) pending: HashMap<usize, PendingPut>,
    pub(crate) in_flight: HashMap<OutboundRequestId, usize>,
    pub(crate) total: usize,
    pub(crate) manifest_targets: Vec<PeerId>,
    pub(crate) manifest_blob: Option<(String, Vec<u8>)>,
    pub(crate) manifest_pending: HashMap<PeerId, PendingPut>,
    pub(crate) manifest_in_flight: HashMap<OutboundRequestId, PeerId>,
    /// Remaining files of a batch upload, processed sequentially.
    pub(crate) remaining: Vec<UploadOptions>,
    /// Completed file results for this upload/batch task.
    pub(crate) results: Vec<UploadOutcome>,
}

#[derive(Debug, Clone)]
pub(crate) struct UploadOutcome {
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

pub(crate) fn abort_download_escrow(
    state: &PeerTaskState,
    swarm: &mut Swarm<PeerBehaviour>,
    bootstraps: &[Multiaddr],
    ledger_enabled: bool,
    primary_relay: Option<PeerId>,
) {
    if !ledger_enabled {
        return;
    }
    let PeerTaskState::Downloading(dl) = state else {
        return;
    };
    if dl.ledger_settled {
        return;
    }
    let Some(download_id) = dl.ledger_download_id.as_ref() else {
        return;
    };
    let Some(relay) = dl
        .ledger_relay
        .or_else(|| select_ledger_relay(bootstraps, swarm, primary_relay))
    else {
        return;
    };
    let _ = swarm.behaviour_mut().ledger.send_request(
        &relay,
        LedgerRequest::TimeoutDownload {
            download_id: download_id.clone(),
        },
    );
    info!(
        "[Ledger] 下载任务失败，已发送托管全额退回请求 download={}",
        short_id(download_id)
    );
}

fn sign_pending_buyer_acks(dl: &mut DownloadRun, local: &str, keypair: Option<&Keypair>) {
    if dl.pending_buyer_acks.is_empty() {
        return;
    }
    let Some(download_id) = dl.ledger_download_id.as_ref() else {
        return;
    };
    for (chunk_id, provider_id, bytes) in std::mem::take(&mut dl.pending_buyer_acks) {
        let payload =
            ledger_protocol::buyer_ack_payload(download_id, local, &chunk_id, &provider_id, bytes);
        let buyer_signature = keypair
            .and_then(|kp| kp.sign(&payload).ok())
            .unwrap_or_default();
        dl.ledger_acks.push(arcanet_ledger::BuyerChunkAck {
            download_id: download_id.clone(),
            buyer: local.to_string(),
            chunk_id,
            provider_id,
            bytes,
            buyer_signature,
        });
    }
}

pub(crate) fn upload_failure_from_state(state: &PeerTaskState, error: &anyhow::Error) -> Option<String> {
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

pub(crate) struct RebalanceJob {
    pub(crate) chunk_id: String,
    pub(crate) target: PeerId,
    pub(crate) attempts: u32,
    pub(crate) in_flight: bool,
    pub(crate) done: bool,
    pub(crate) failed: bool,
    pub(crate) size: u64,
}

pub(crate) struct RebalanceManifestJob {
    pub(crate) lookup_key: String,
    pub(crate) target: PeerId,
    pub(crate) attempts: u32,
    pub(crate) in_flight: bool,
    pub(crate) done: bool,
    pub(crate) failed: bool,
}

pub(crate) struct RebalanceRun {
    pub(crate) opts: RebalanceOptions,
    pub(crate) initialized: bool,
    pub(crate) jobs: Vec<RebalanceJob>,
    pub(crate) in_flight: HashMap<OutboundRequestId, usize>,
    pub(crate) manifest_jobs: Vec<RebalanceManifestJob>,
    pub(crate) manifest_blobs: HashMap<String, Vec<u8>>,
    pub(crate) manifest_in_flight: HashMap<OutboundRequestId, usize>,
    /// Chunk ids that placement assigns to this node for at least one book;
    /// they must not be deleted even if another book assigns them remotely.
    pub(crate) keep_local: HashSet<String>,
    pub(crate) pushed: usize,
    pub(crate) failed: usize,
    pub(crate) freed_bytes: u64,
    pub(crate) wait_logged: Option<usize>,
    pub(crate) wait_since: Option<Instant>,
}

pub(crate) struct ProbeRun {
    pub(crate) started: Instant,
    pub(crate) wait: Duration,
}

pub(crate) struct ManifestResolveRun {
    pub(crate) opts: DownloadByMd5Options,
    pub(crate) lookup_key: String,
    pub(crate) started: Instant,
    pub(crate) last_provider_query: Option<Instant>,
    pub(crate) provider_queries: HashSet<kad::QueryId>,
    pub(crate) providers: HashSet<PeerId>,
    pub(crate) last_requested: HashMap<PeerId, Instant>,
    pub(crate) in_flight: HashMap<OutboundRequestId, PeerId>,
    pub(crate) bad_peers: HashSet<PeerId>,
    pub(crate) resolved: Option<(ManifestEnvelope, Vec<u8>)>,
    pub(crate) wait_logged: bool,
}

pub(crate) struct PendingFetch {
    pub(crate) attempts: u32,
    pub(crate) in_flight: bool,
    pub(crate) tried: HashSet<PeerId>,
}

pub(crate) struct DownloadRun {
    pub(crate) opts: DownloadOptions,
    pub(crate) manifest_id: String,
    pub(crate) manifest: CoreManifest,
    pub(crate) metadata: BookMetadata,
    pub(crate) collected: HashMap<String, Vec<u8>>,
    pub(crate) pending: HashMap<String, PendingFetch>,
    pub(crate) in_flight: HashMap<OutboundRequestId, String>,
    pub(crate) total: usize,
    pub(crate) initialized: bool,
    pub(crate) last_progress: Instant,
    pub(crate) provider_queries: HashMap<kad::QueryId, String>,
    pub(crate) provider_tried_queries: HashSet<String>,
    pub(crate) known_providers: HashMap<String, Vec<PeerId>>,
    /// Set for downloads resolved from `md5:`; the restored file must match it.
    pub(crate) expected_md5: Option<String>,
    pub(crate) ledger_download_id: Option<String>,
    pub(crate) ledger_relay: Option<PeerId>,
    pub(crate) ledger_price_units: Option<u64>,
    pub(crate) ledger_ticket: Option<DownloadTicket>,
    pub(crate) pending_buyer_acks: Vec<(String, String, u64)>,
    pub(crate) ledger_acks: Vec<arcanet_ledger::BuyerChunkAck>,
    pub(crate) ledger_open_request: Option<OutboundRequestId>,
    pub(crate) ledger_open_sent_at: Option<Instant>,
    pub(crate) ledger_wait_started: Option<Instant>,
    pub(crate) ledger_open_confirmed: bool,
    pub(crate) ledger_failure: Option<String>,
    pub(crate) ledger_settled: bool,
    pub(crate) ledger_settle_request: Option<OutboundRequestId>,
    pub(crate) ledger_settle_sent_at: Option<Instant>,
    pub(crate) ledger_settlement: Option<arcanet_ledger::SettlementOutcome>,
    pub(crate) ledger_settle_error: Option<String>,
    pub(crate) output_written: Option<PathBuf>,
}

fn download_completion_summary(
    output: &Path,
    ledger_enabled: bool,
    price_units: Option<u64>,
    outcome: Option<&arcanet_ledger::SettlementOutcome>,
    settle_error: Option<&str>,
) -> String {
    let path_text = output.display();
    if !ledger_enabled {
        return format!("下载完成：{path_text}");
    }
    if let Some(outcome) = outcome {
        let paid = price_units.unwrap_or_else(|| outcome.total_units());
        let providers_total: u64 = outcome.provider_payouts.values().sum();
        let random_total = outcome.random_peer.as_ref().map(|x| x.1).unwrap_or(0)
            + outcome.random_relay.as_ref().map(|x| x.1).unwrap_or(0);
        return format!(
            "下载完成：{path_text}（托管结算：锁定 {}，提供者 {}，随机奖励 {}，销毁 {}，退回 {}）",
            arcanet_ledger::format_arc(paid),
            arcanet_ledger::format_arc(providers_total),
            arcanet_ledger::format_arc(random_total),
            arcanet_ledger::format_arc(outcome.burned_units),
            arcanet_ledger::format_arc(outcome.refund_units),
        );
    }
    if price_units.is_none() && settle_error.is_none() {
        return format!("下载完成（本地命中全部分片，未扣费）：{path_text}");
    }
    let reason = settle_error.unwrap_or("等待中继超时自动结算");
    format!("下载完成：{path_text}（文件已保存，结算回执待确认：{reason}）")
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
        ledger_price_units: None,
        ledger_ticket: None,
        pending_buyer_acks: Vec::new(),
        ledger_acks: Vec::new(),
        ledger_open_request: None,
        ledger_open_sent_at: None,
        ledger_wait_started: None,
        ledger_open_confirmed: false,
        ledger_failure: None,
        ledger_settled: false,
        ledger_settle_request: None,
        ledger_settle_sent_at: None,
        ledger_settlement: None,
        ledger_settle_error: None,
        output_written: None,
    })
}

/// Find a local manifest by normalized MD5 metadata.

pub(crate) enum PeerTaskState {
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

pub(crate) enum TaskDrive {
    Continue,
    Finished(Option<String>),
}

pub(crate) fn handle_chunk_response(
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
                    debug!(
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
                    debug!(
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
                        debug!(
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
                    debug!("[Rebalance] 分片 {} 已推送至 {}", short_id(&chunk_id), peer);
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

pub(crate) fn handle_outbound_failure(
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

pub(crate) struct PeerObservations<'a> {
    pub(crate) rtts: &'a HashMap<PeerId, Duration>,
    pub(crate) relays: &'a HashSet<PeerId>,
    pub(crate) provider_queue: &'a mut VecDeque<String>,
    pub(crate) import_claim_queue: &'a mut VecDeque<(String, String)>,
    pub(crate) import_claims_in_flight: &'a mut HashMap<OutboundRequestId, Vec<(String, String)>>,
    pub(crate) manifest_reg_seen: &'a mut HashSet<String>,
    pub(crate) ledger_keypair: Option<&'a Keypair>,
    pub(crate) ledger_enabled: bool,
    pub(crate) ledger_registered: bool,
    pub(crate) primary_ledger_relay: Option<PeerId>,
}

impl PeerObservations<'_> {
    fn enqueue_imported_books(&mut self, books: impl IntoIterator<Item = (String, String)>) {
        if self.ledger_enabled {
            self.import_claim_queue.extend(books);
        }
    }

    fn flush_imported_books(
        &mut self,
        swarm: &mut Swarm<PeerBehaviour>,
        bootstraps: &[Multiaddr],
        manifest_dir: &Path,
    ) -> usize {
        if !self.ledger_enabled || !self.ledger_registered {
            return 0;
        }
        let Some(relay) = select_ledger_relay(bootstraps, swarm, self.primary_ledger_relay) else {
            return 0;
        };
        flush_ledger_import_claims(
            &mut swarm.behaviour_mut().ledger,
            relay,
            manifest_dir,
            self.import_claim_queue,
            self.import_claims_in_flight,
            self.manifest_reg_seen,
        )
    }
}

fn prepare_upload_artifact(opts: &UploadOptions) -> Result<(EncodedBook, BookMetadata)> {
    let file_data = fs::read(&opts.file)
        .with_context(|| format!("读取待导入/上传文件失败: {}", opts.file.display()))?;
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
    Ok((encoded, metadata))
}

pub(crate) fn drive_task(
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
                let (encoded, metadata) = prepare_upload_artifact(opts)?;
                let book_md5 = encoded.md5.clone();
                let envelope = ManifestEnvelope::new(encoded.manifest, metadata)?;
                let book_id = envelope.core.book_id.clone();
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
                    write_manifest(&store_dir.join(format!("{}.json", book_id)))?;
                }
                info!(
                    "[LocalImport] 完成: book_id={} manifest_id={} md5={} chunks={} 仅存储于本机，未分发",
                    book_id,
                    envelope.manifest_id,
                    book_md5,
                    encoded.chunks.len()
                );
                obs.enqueue_imported_books([(book_id.clone(), book_md5)]);
                results.push(UploadOutcome::success(
                    &opts.file,
                    format!(
                        "本地导入完成，book_id={}，chunks={}",
                        book_id,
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
                obs.flush_imported_books(swarm, bootstraps, manifest_dir);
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

            let (encoded, metadata) = prepare_upload_artifact(opts)?;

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
                    debug!(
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
                        debug!(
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
                obs.enqueue_imported_books([(
                    up.manifest.book_id.clone(),
                    up.metadata.md5.clone().unwrap_or_default(),
                )]);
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
                obs.flush_imported_books(swarm, bootstraps, manifest_dir);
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
                    debug!(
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
                            debug!("[Download] 本地命中分片 {} ({} 字节)", short_id(&id), len);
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

            let ledger_enabled = obs.ledger_enabled;
            if ledger_enabled && dl.ledger_download_id.is_none() && !dl.pending.is_empty() {
                let relay = crate::ledger_sync::select_ledger_relay(
                    bootstraps,
                    swarm,
                    obs.primary_ledger_relay,
                );
                if let Some(relay) = relay {
                    dl.ledger_wait_started = None;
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
                            manifest_id: Some(dl.manifest_id.clone()),
                        },
                    );
                    dl.ledger_download_id = Some(download_id);
                    dl.ledger_relay = Some(relay);
                    dl.ledger_open_request = Some(request_id);
                    dl.ledger_open_sent_at = Some(Instant::now());
                } else {
                    let started = dl.ledger_wait_started.get_or_insert_with(Instant::now);
                    if started.elapsed() > ONE_SHOT_WAIT_TIMEOUT {
                        bail!(
                            "已启用账本，但 {} 秒内未连接到可用 relay，无法开启下载托管",
                            ONE_SHOT_WAIT_TIMEOUT.as_secs()
                        );
                    }
                }
            }
            if dl.ledger_open_confirmed {
                let local = swarm.local_peer_id().to_string();
                sign_pending_buyer_acks(dl, &local, obs.ledger_keypair);
            }

            if dl.pending.is_empty() {
                if dl.ledger_download_id.is_some() && !dl.ledger_open_confirmed {
                    return Ok(TaskDrive::Continue);
                }
                let output = if let Some(existing) = dl.output_written.clone() {
                    existing
                } else {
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
                    dl.output_written = Some(output.clone());
                    let local = swarm.local_peer_id().to_string();
                    sign_pending_buyer_acks(dl, &local, obs.ledger_keypair);
                    if let (Some(download_id), Some(relay)) =
                        (dl.ledger_download_id.clone(), dl.ledger_relay)
                    {
                        if !dl.ledger_settled {
                            let req_id = swarm.behaviour_mut().ledger.send_request(
                                &relay,
                                LedgerRequest::SettleDownload {
                                    download_id,
                                    acks: dl.ledger_acks.clone(),
                                },
                            );
                            dl.ledger_settle_request = Some(req_id);
                            dl.ledger_settle_sent_at = Some(Instant::now());
                            dl.ledger_settled = true;
                        }
                    }
                    output
                };

                if dl.ledger_download_id.is_none() {
                    return Ok(TaskDrive::Finished(Some(download_completion_summary(
                        &output,
                        ledger_enabled,
                        None,
                        None,
                        None,
                    ))));
                }
                if let Some(outcome) = dl.ledger_settlement.as_ref() {
                    return Ok(TaskDrive::Finished(Some(download_completion_summary(
                        &output,
                        true,
                        dl.ledger_price_units,
                        Some(outcome),
                        None,
                    ))));
                }
                if dl.ledger_settle_error.is_some()
                    || dl
                        .ledger_settle_sent_at
                        .is_some_and(|sent| sent.elapsed() > Duration::from_secs(20))
                {
                    return Ok(TaskDrive::Finished(Some(download_completion_summary(
                        &output,
                        true,
                        dl.ledger_price_units,
                        None,
                        dl.ledger_settle_error.as_deref(),
                    ))));
                }
                return Ok(TaskDrive::Continue);
            }

            // Gate remote chunk fetches until the relay confirms escrow lock so
            // failed/unfunded downloads never pull remote chunks beforehand.
            if ledger_enabled && !dl.ledger_open_confirmed {
                return Ok(TaskDrive::Continue);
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
                debug!("[Download] 查询分片 {} 的 provider", short_id(&id));
            }

            let mut budget = MAX_INFLIGHT_FETCH.saturating_sub(dl.in_flight.len());
            if budget == 0 {
                return Ok(TaskDrive::Continue);
            }
            let ticket_provider = dl.ledger_ticket.as_ref().map(|ticket| TicketPaymentProvider {
                ticket,
                price_units: dl
                    .ledger_price_units
                    .unwrap_or(arcanet_ledger::UNITS_PER_ARC),
            });
            let zero_provider = ZeroCostPaymentProvider;
            let provider: &dyn PaymentProvider = match &ticket_provider {
                Some(tp) => tp,
                None => &zero_provider,
            };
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
                        debug!(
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
                        debug!(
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
            if !report.imported_books.is_empty() {
                obs.enqueue_imported_books(report.imported_books.clone());
                obs.flush_imported_books(swarm, bootstraps, manifest_dir);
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

pub(crate) fn task_to_state(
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
                ledger_price_units: None,
                ledger_ticket: None,
                pending_buyer_acks: Vec::new(),
                ledger_acks: Vec::new(),
                ledger_open_request: None,
                ledger_open_sent_at: None,
                ledger_wait_started: None,
                ledger_open_confirmed: false,
                ledger_failure: None,
                ledger_settled: false,
                ledger_settle_request: None,
                ledger_settle_sent_at: None,
                ledger_settlement: None,
                ledger_settle_error: None,
                output_written: None,
            })
        }
        PeerTask::Probe(opts) => PeerTaskState::Probing(ProbeRun {
            started: Instant::now(),
            wait: Duration::from_secs(opts.wait_secs.min(60)),
        }),
        PeerTask::Rebalance(opts) => PeerTaskState::Rebalancing(initial_rebalance_run(opts)),
    })
}

struct TicketPaymentProvider<'a> {
    ticket: &'a DownloadTicket,
    price_units: u64,
}

impl PaymentProvider for TicketPaymentProvider<'_> {
    fn authorize(&self) -> Vec<u8> {
        cbor4ii::serde::to_vec(Vec::new(), self.ticket).unwrap_or_default()
    }

    fn billed_ac(&self) -> f64 {
        self.price_units as f64 / arcanet_ledger::UNITS_PER_ARC as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_completion_summary_formats_free_local_and_settled_outcomes() {
        let out = Path::new("downloads/book.pdf");
        assert_eq!(
            download_completion_summary(out, false, None, None, None),
            "下载完成：downloads/book.pdf"
        );
        assert_eq!(
            download_completion_summary(out, true, None, None, None),
            "下载完成（本地命中全部分片，未扣费）：downloads/book.pdf"
        );

        let mut payouts = std::collections::BTreeMap::new();
        payouts.insert("peerA".to_string(), 50_000_000);
        let outcome = arcanet_ledger::SettlementOutcome {
            provider_payouts: payouts,
            random_peer: Some(("peerB".into(), 15_000_000)),
            random_relay: Some(("relay1".into(), 5_000_000)),
            burned_units: 30_000_000,
            refund_units: 0,
        };
        let summary = download_completion_summary(
            out,
            true,
            Some(100_000_000),
            Some(&outcome),
            None,
        );
        assert!(summary.contains("锁定 1 ARC"));
        assert!(summary.contains("提供者 0.5 ARC"));
        assert!(summary.contains("随机奖励 0.2 ARC"));
        assert!(summary.contains("销毁 0.3 ARC"));

        let fallback = download_completion_summary(
            out,
            true,
            Some(100_000_000),
            None,
            Some("timeout"),
        );
        assert!(fallback.contains("结算回执待确认：timeout"));
    }

    #[test]
    fn prepare_upload_artifact_and_import_claim_queue_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "arcanet-peer-tasks-upload-prep-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.pdf");
        fs::write(&file, b"%PDF-1.7 sample content for import claim test").unwrap();

        let opts = UploadOptions {
            file: file.clone(),
            title: "Sample".into(),
            author: "Tester".into(),
            targets: Vec::new(),
            manifest_out: None,
            manifest_store_dir: None,
            local_only: true,
        };
        let (encoded, metadata) = prepare_upload_artifact(&opts).unwrap();
        assert_eq!(metadata.format.as_deref(), Some("pdf"));
        assert_eq!(metadata.md5.as_deref(), Some(encoded.md5.as_str()));
        assert_eq!(metadata.sources[0].source, "local_upload");

        let rtts = HashMap::new();
        let relays = HashSet::new();
        let mut provider_queue = VecDeque::new();
        let mut import_claim_queue = VecDeque::new();
        let mut import_claims_in_flight = HashMap::new();
        let mut manifest_reg_seen = HashSet::new();

        let mut disabled_obs = PeerObservations {
            rtts: &rtts,
            relays: &relays,
            provider_queue: &mut provider_queue,
            import_claim_queue: &mut import_claim_queue,
            import_claims_in_flight: &mut import_claims_in_flight,
            manifest_reg_seen: &mut manifest_reg_seen,
            ledger_keypair: None,
            ledger_enabled: false,
            ledger_registered: false,
            primary_ledger_relay: None,
        };
        disabled_obs.enqueue_imported_books([(encoded.manifest.book_id.clone(), encoded.md5.clone())]);
        assert!(import_claim_queue.is_empty());

        let mut enabled_obs = PeerObservations {
            rtts: &rtts,
            relays: &relays,
            provider_queue: &mut provider_queue,
            import_claim_queue: &mut import_claim_queue,
            import_claims_in_flight: &mut import_claims_in_flight,
            manifest_reg_seen: &mut manifest_reg_seen,
            ledger_keypair: None,
            ledger_enabled: true,
            ledger_registered: true,
            primary_ledger_relay: None,
        };
        enabled_obs.enqueue_imported_books([(encoded.manifest.book_id.clone(), encoded.md5.clone())]);
        assert_eq!(import_claim_queue.len(), 1);
        assert_eq!(
            import_claim_queue.front(),
            Some(&(encoded.manifest.book_id, encoded.md5))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

