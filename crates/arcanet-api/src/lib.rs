//! Local HTTP/SSE API for the ArcaNet daemon and desktop UI.
//!
//! Binds to `127.0.0.1:17420` by default (config `api.bind`) and exposes
//! status, library, lookup, config and diagnostics to the desktop GUI.

use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use arcanet_config::Config;
use arcanet_core::ManifestEnvelope;
use arcanet_p2p::{
    DaemonStatus, DownloadByMd5Options, DownloadOptions, ImportOptions, ImportTaskOptions,
    PeerTask, RebalanceOptions, UploadOptions,
};
use arcanet_storage::inspect_vault_readonly;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{sse::Event, sse::Sse, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use futures::Stream;
use libp2p::{identity::Keypair, PeerId};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

#[derive(Clone)]
pub struct DaemonControl {
    pub status: Arc<Mutex<DaemonStatus>>,
    pub task_tx: UnboundedSender<PeerTask>,
}

#[derive(Clone)]
pub struct ApiState {
    pub config_path: PathBuf,
    pub control: Option<DaemonControl>,
}

fn load_config(state: &ApiState) -> Result<(Config, PathBuf)> {
    Ok(Config::load(Some(&state.config_path))?)
}

fn peer_id_of(data_dir: &Path) -> Option<String> {
    let bytes = fs::read(data_dir.join("identity.key")).ok()?;
    let kp = Keypair::from_protobuf_encoding(&bytes).ok()?;
    Some(PeerId::from(kp.public()).to_string())
}

fn manifest_count(dir: &Path) -> usize {
    if !dir.is_dir() {
        return 0;
    }
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
                .count()
        })
        .unwrap_or(0)
}

fn snapshot(
    config: &Config,
    config_path: &Path,
    control: Option<&DaemonControl>,
) -> serde_json::Value {
    let data_dir = config.identity.data_dir.clone();
    let manifest_dir = config.manifest_dir();
    let peer_id = peer_id_of(&data_dir);
    let vault_root = data_dir.join("vault");
    let managed_stats = control
        .and_then(|c| c.status.lock().ok())
        .and_then(|guard| guard.vault_chunk_count.zip(guard.vault_usage_bytes));
    let (vault_exists, chunk_count, usage_bytes, quota_bytes) =
        if let Some((chunk_count, usage_bytes)) = managed_stats {
            (
                vault_root.is_dir(),
                chunk_count,
                usage_bytes,
                config.network.quota_bytes,
            )
        } else if vault_root.is_dir() {
            match inspect_vault_readonly(&vault_root) {
                Ok(stats) => (
                    true,
                    stats.chunk_count,
                    stats.usage_bytes,
                    config.network.quota_bytes,
                ),
                Err(_) => (true, 0, 0, config.network.quota_bytes),
            }
        } else {
            (false, 0, 0, config.network.quota_bytes)
        };
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "config_path": config_path.display().to_string(),
        "mode": config.network.mode.to_string(),
        "data_dir": data_dir.display().to_string(),
        "manifest_dir": manifest_dir.display().to_string(),
        "peer_id": peer_id,
        "vault": {
            "exists": vault_exists,
            "chunk_count": chunk_count,
            "usage_bytes": usage_bytes,
            "quota_bytes": quota_bytes,
        },
        "manifest_count": manifest_count(&manifest_dir),
        "bootstrap_count": config.network.bootstraps.len(),
        "ui_language": config.ui.language,
        "volunteer": {
            "display_name": config.volunteer.display_name,
            "consent_attribution": config.volunteer.consent_attribution,
        },
    })
}

fn read_manifests(manifest_dir: &Path) -> Vec<(PathBuf, ManifestEnvelope)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return out;
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(env) = ManifestEnvelope::from_json(&text) {
            out.push((path, env));
        }
    }
    out.sort_by(|a, b| a.1.metadata.title.cmp(&b.1.metadata.title));
    out
}

fn status_value(state: &ApiState) -> serde_json::Value {
    let Ok((config, path)) = load_config(state) else {
        return json!({});
    };
    let mut value = snapshot(&config, &path, state.control.as_ref());
    let daemon = state
        .control
        .as_ref()
        .and_then(|c| c.status.lock().ok())
        .and_then(|guard| serde_json::to_value(&*guard).ok())
        .unwrap_or_else(|| json!({"running": false}));
    value["daemon"] = daemon;
    value
}

async fn status(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    let value = status_value(&state);
    if value.get("version").is_some() {
        Json(value).into_response()
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "无法读取配置").into_response()
    }
}

fn submit_task(state: &ApiState, task: PeerTask) -> axum::response::Response {
    let Some(control) = &state.control else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "daemon control unavailable：请通过 `arcanet-node run` 启动常驻节点",
        )
            .into_response();
    };
    {
        let Ok(mut status) = control.status.lock() else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "daemon status lock failed",
            )
                .into_response();
        };
        if status.current_task.is_some() {
            return (
                StatusCode::CONFLICT,
                format!(
                    "已有任务执行中：{}",
                    status.current_task.clone().unwrap_or_default()
                ),
            )
                .into_response();
        }
        status.current_task = Some("任务排队中".into());
    }
    if control.task_tx.send(task).is_err() {
        if let Ok(mut status) = control.status.lock() {
            status.current_task = None;
        }
        return (StatusCode::SERVICE_UNAVAILABLE, "节点任务通道已关闭").into_response();
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({"ok": true, "state": "queued"})),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct DownloadRequest {
    alias: String,
    #[serde(default)]
    output: Option<String>,
}

async fn task_download(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<DownloadRequest>,
) -> impl IntoResponse {
    let Ok((config, _)) = load_config(&state) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法读取配置").into_response();
    };
    let alias = req.alias.trim().to_string();
    if alias.is_empty() {
        return (StatusCode::BAD_REQUEST, "alias 不能为空").into_response();
    }
    let output = req
        .output
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let dir = config.identity.data_dir.join("downloads");
            let _ = fs::create_dir_all(&dir);
            dir
        });
    let hex = alias
        .strip_prefix("md5:")
        .or_else(|| alias.strip_prefix("MD5:"))
        .unwrap_or(&alias);
    let task = if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        PeerTask::DownloadByMd5(DownloadByMd5Options {
            md5: hex.to_ascii_lowercase(),
            output,
        })
    } else {
        PeerTask::Download(DownloadOptions {
            manifest: PathBuf::from(&alias),
            output,
        })
    };
    submit_task(&state, task)
}

#[derive(Debug, Deserialize)]
struct UploadRequest {
    /// Single-file compatibility field.
    #[serde(default)]
    file: Option<String>,
    /// Multi-file upload (GUI file picker supports multi-select).
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    author: Option<String>,
    /// true: store locally only (single node, no network distribution).
    #[serde(default)]
    local_only: bool,
}

async fn task_upload(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<UploadRequest>,
) -> impl IntoResponse {
    let Ok((config, _)) = load_config(&state) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法读取配置").into_response();
    };
    let mut files: Vec<String> = Vec::new();
    for raw in req.files.into_iter().chain(req.file) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && !files.contains(&trimmed) {
            files.push(trimmed);
        }
    }
    if files.is_empty() {
        return (StatusCode::BAD_REQUEST, "请至少选择一个文件").into_response();
    }
    let mut targets = Vec::new();
    for raw in &config.tasks.upload_targets {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        match raw.parse() {
            Ok(peer) => targets.push(peer),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("tasks.upload_targets 含非法 PeerId: {raw}"),
                )
                    .into_response();
            }
        }
    }
    let multi = files.len() > 1;
    let title_field = req
        .title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let author = req.author.unwrap_or_default();
    let mut items = Vec::with_capacity(files.len());
    for raw in files {
        let file = PathBuf::from(raw);
        if !file.is_file() {
            return (
                StatusCode::BAD_REQUEST,
                format!("文件不存在: {}", file.display()),
            )
                .into_response();
        }
        let title = match (&title_field, multi) {
            (Some(title), false) => title.clone(),
            _ => file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("untitled")
                .to_string(),
        };
        items.push(UploadOptions {
            file,
            title,
            author: author.clone(),
            manifest_out: None,
            manifest_store_dir: Some(config.manifest_dir()),
            targets: targets.clone(),
            local_only: req.local_only,
        });
    }
    let task = if items.len() == 1 {
        PeerTask::Upload(items.remove(0))
    } else {
        PeerTask::UploadBatch(items)
    };
    submit_task(&state, task)
}

#[derive(Debug, Deserialize)]
struct ImportRequest {
    path: String,
    #[serde(default)]
    metadata: Vec<String>,
    #[serde(default)]
    max_file_size: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    dry_run: bool,
    /// false: local-only import (works with a single online node);
    /// true: import then Rebalance to network storage nodes.
    #[serde(default)]
    share: bool,
}

async fn task_import(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ImportRequest>,
) -> impl IntoResponse {
    if load_config(&state).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法读取配置").into_response();
    }
    let path = PathBuf::from(req.path.trim());
    if !path.exists() {
        return (
            StatusCode::BAD_REQUEST,
            format!("导入路径不存在: {}", path.display()),
        )
            .into_response();
    }
    let metadata: Vec<PathBuf> = req
        .metadata
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    let options = ImportOptions {
        path,
        metadata,
        max_file_size: req.max_file_size.unwrap_or(32 * 1024 * 1024),
        limit: req.limit,
        dry_run: req.dry_run,
        md5_cache: None,
    };
    let task = PeerTask::Import(ImportTaskOptions {
        import: options,
        share: req.share && !req.dry_run,
    });
    submit_task(&state, task)
}

#[derive(Debug, Deserialize, Default)]
struct RebalanceRequest {
    #[serde(default)]
    dry_run: bool,
}

async fn task_rebalance(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<RebalanceRequest>,
) -> impl IntoResponse {
    let Ok((config, _)) = load_config(&state) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法读取配置").into_response();
    };
    let task = PeerTask::Rebalance(RebalanceOptions {
        manifests_dir: config.manifest_dir(),
        dry_run: req.dry_run,
        limit: None,
    });
    submit_task(&state, task)
}

async fn library(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let (config, _) = match load_config(&state) {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let filter = params.get("filter").map(|s| s.to_lowercase());
    let items: Vec<_> = read_manifests(&config.manifest_dir())
        .into_iter()
        .filter(|(_, env)| {
            let Some(f) = &filter else { return true };
            if f.is_empty() {
                return true;
            }
            let hay = format!(
                "{}\n{}\n{}\n{}\n{}\n{}\n{}",
                env.metadata.original_filename.as_deref().unwrap_or(""),
                env.metadata.format.as_deref().unwrap_or(""),
                env.metadata.title,
                env.metadata.author,
                env.metadata.md5.as_deref().unwrap_or(""),
                env.metadata.duxiu_ssid.as_deref().unwrap_or(""),
                env.core.book_id
            )
            .to_lowercase();
            hay.contains(f)
        })
        .map(|(path, env)| {
            json!({
                "original_filename": env.metadata.original_filename,
                "format": env.metadata.format,
                "title": env.metadata.title,
                "author": env.metadata.author,
                "size": env.core.original_size,
                "md5": env.metadata.md5,
                "duxiu_ssid": env.metadata.duxiu_ssid,
                "book_id": env.core.book_id,
                "manifest_id": env.manifest_id,
                "manifest_path": path.display().to_string(),
            })
        })
        .collect();
    Json(json!({ "count": items.len(), "items": items })).into_response()
}

async fn lookup(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let (config, _) = match load_config(&state) {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let Some(q) = params.get("q").cloned() else {
        return (StatusCode::BAD_REQUEST, "missing q").into_response();
    };
    let q = q.trim();
    let (kind, value) = if let Some(v) = q.strip_prefix("md5:") {
        ("md5", v.trim().to_ascii_lowercase())
    } else if let Some(v) = q.strip_prefix("aacid:") {
        ("aacid", v.trim().to_string())
    } else if let Some(v) = q.strip_prefix("duxiu:") {
        let v = v.trim();
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return (StatusCode::BAD_REQUEST, "duxiu:<ssid> must be digits").into_response();
        }
        ("duxiu", v.to_string())
    } else if let Some(v) = q.strip_prefix("book:") {
        ("book", v.trim().to_ascii_lowercase())
    } else if q.len() == 32 {
        ("md5", q.to_ascii_lowercase())
    } else if q.len() >= 8 && q.len() <= 64 {
        ("book", q.to_ascii_lowercase())
    } else {
        return (
            StatusCode::BAD_REQUEST,
            "use md5:<hex> / aacid:<...> / duxiu:<ssid> / book:<hex>",
        )
            .into_response();
    };
    let matches: Vec<_> = read_manifests(&config.manifest_dir())
        .into_iter()
        .filter(|(_, env)| match kind {
            "md5" => {
                env.metadata.md5.as_deref() == Some(value.as_str())
                    || env
                        .metadata
                        .sources
                        .iter()
                        .any(|s| s.md5.as_deref() == Some(value.as_str()))
            }
            "aacid" => env
                .metadata
                .sources
                .iter()
                .any(|s| s.aacid.as_deref() == Some(value.as_str())),
            "duxiu" => env.metadata.duxiu_ssid.as_deref() == Some(value.as_str()),
            "book" => env.core.book_id.starts_with(&value),
            _ => false,
        })
        .map(|(path, env)| {
            json!({
                "original_filename": env.metadata.original_filename,
                "format": env.metadata.format,
                "book_id": env.core.book_id,
                "manifest_id": env.manifest_id,
                "title": env.metadata.title,
                "author": env.metadata.author,
                "size": env.core.original_size,
                "md5": env.metadata.md5,
                "duxiu_ssid": env.metadata.duxiu_ssid,
                "manifest_path": path.display().to_string(),
            })
        })
        .collect();
    Json(json!({ "count": matches.len(), "items": matches })).into_response()
}

async fn get_config(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    match load_config(&state) {
        Ok((config, path)) => {
            Json(json!({ "path": path.display().to_string(), "config": config })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn put_config(
    State(state): State<Arc<ApiState>>,
    Json(config): Json<Config>,
) -> impl IntoResponse {
    if let Err(e) = config.save(&state.config_path) {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }
    Json(json!({ "ok": true })).into_response()
}

async fn diagnostics(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    match load_config(&state) {
        Ok((config, path)) => {
            Json(snapshot(&config, &path, state.control.as_ref())).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn events(
    State(state): State<Arc<ApiState>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let stream = futures::stream::unfold(state, |state| async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let payload = serde_json::to_string(&status_value(&state)).unwrap_or_else(|_| "{}".into());
        Some((Ok(Event::default().event("status").data(payload)), state))
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

async fn ledger_call(
    request: arcanet_p2p::ledger_protocol::LedgerRequest,
) -> axum::response::Response {
    let result =
        tokio::task::spawn_blocking(move || arcanet_p2p::send_ledger_command(request)).await;
    let response = match result {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": e})),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": e.to_string()})),
            )
                .into_response();
        }
    };
    let checkpoint_signature_valid = arcanet_p2p::verify_checkpoint_signature(&response);
    match response {
        arcanet_p2p::ledger_protocol::LedgerResponse::Ok { message } => {
            Json(json!({"ok": true, "message": message})).into_response()
        }
        arcanet_p2p::ledger_protocol::LedgerResponse::Account {
            registered,
            is_relay,
            balance_units,
            online_minutes,
            checkpoint_hash,
            faucet_claimed,
        } => Json(json!({
            "ok": true,
            "registered": registered,
            "is_relay": is_relay,
            "balance_units": balance_units,
            "online_minutes": online_minutes,
            "checkpoint_hash": checkpoint_hash,
            "faucet_claimed": faucet_claimed,
        }))
        .into_response(),
        arcanet_p2p::ledger_protocol::LedgerResponse::Checkpoint {
            network_id,
            genesis_hash,
            seq,
            hash,
            relay,
            relay_signature,
        } => Json(json!({
            "ok": true,
            "network_id": network_id,
            "genesis_hash": genesis_hash,
            "seq": seq,
            "hash": hash,
            "relay": relay,
            "signature_verified": checkpoint_signature_valid,
            "relay_signature_hex": relay_signature
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        }))
        .into_response(),
        arcanet_p2p::ledger_protocol::LedgerResponse::Transferred {
            from,
            to,
            amount_units,
            net_units,
            tax_burned_units,
            balance_units,
        } => Json(json!({
            "ok": true,
            "from": from,
            "to": to,
            "amount_units": amount_units,
            "net_units": net_units,
            "tax_burned_units": tax_burned_units,
            "balance_units": balance_units,
        }))
        .into_response(),
        arcanet_p2p::ledger_protocol::LedgerResponse::History { peer, entries } => Json(json!({
            "ok": true,
            "peer": peer,
            "entries": entries,
        }))
        .into_response(),
        arcanet_p2p::ledger_protocol::LedgerResponse::Details {
            peer,
            registered,
            balance_units,
            download_price_units,
            storage_weight_bytes,
            storage_chunk_count,
            storage_valid_until_hour,
            current_hour,
            active_vesting_batches,
            vesting_remaining_units,
            vesting_paid_units,
            import_batches,
            pending_demand_books,
        } => Json(json!({
            "ok": true,
            "peer": peer,
            "registered": registered,
            "balance_units": balance_units,
            "download_price_units": download_price_units,
            "storage_weight_bytes": storage_weight_bytes,
            "storage_chunk_count": storage_chunk_count,
            "storage_valid_until_hour": storage_valid_until_hour,
            "current_hour": current_hour,
            "active_vesting_batches": active_vesting_batches,
            "vesting_remaining_units": vesting_remaining_units,
            "vesting_paid_units": vesting_paid_units,
            "import_batches": import_batches,
            "pending_demand_books": pending_demand_books,
        }))
        .into_response(),
        arcanet_p2p::ledger_protocol::LedgerResponse::Error { message } => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": message})),
        )
            .into_response(),
        other => Json(json!({"ok": true, "result": format!("{other:?}")})).into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct LedgerAccountQuery {
    #[serde(default)]
    peer: Option<String>,
}

async fn ledger_account(Query(query): Query<LedgerAccountQuery>) -> axum::response::Response {
    let request = match query.peer.map(|peer| peer.trim().to_string()) {
        Some(peer) if !peer.is_empty() => {
            arcanet_p2p::ledger_protocol::LedgerRequest::QueryAccountOf { peer }
        }
        _ => arcanet_p2p::ledger_protocol::LedgerRequest::QueryAccount,
    };
    ledger_call(request).await
}

async fn ledger_faucet() -> axum::response::Response {
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::Faucet).await
}

async fn ledger_checkpoint() -> axum::response::Response {
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::QueryCheckpoint).await
}

async fn ledger_reset() -> axum::response::Response {
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::ResetTestnet).await
}

#[derive(Debug, Deserialize, Default)]
struct LedgerHistoryQuery {
    #[serde(default)]
    peer: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

async fn ledger_history(Query(query): Query<LedgerHistoryQuery>) -> axum::response::Response {
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::QueryHistory {
        peer: query
            .peer
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty()),
        limit: query.limit.unwrap_or(100),
    })
    .await
}

#[derive(serde::Deserialize)]
struct LedgerTransferBody {
    to: String,
    amount_units: u64,
}

async fn ledger_transfer(Json(body): Json<LedgerTransferBody>) -> axum::response::Response {
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::Transfer {
        to: body.to,
        amount_units: body.amount_units,
    })
    .await
}

async fn ledger_details(Query(query): Query<LedgerAccountQuery>) -> axum::response::Response {
    let peer = query
        .peer
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    ledger_call(arcanet_p2p::ledger_protocol::LedgerRequest::QueryDetails { peer }).await
}

async fn ledger_quote(State(state): State<Arc<ApiState>>) -> axum::response::Response {
    let Ok((config, _)) = load_config(&state) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "无法读取配置"})),
        )
            .into_response();
    };
    if !config.ledger.enabled {
        return Json(json!({
            "ok": true,
            "enabled": false,
            "registered": false,
            "balance_units": 0,
            "price_units": 0,
            "affordable": true,
            "faucet_claimed": config.ledger.faucet_claimed,
        }))
        .into_response();
    }
    let account_res = tokio::task::spawn_blocking(|| {
        arcanet_p2p::send_ledger_command(arcanet_p2p::ledger_protocol::LedgerRequest::QueryAccount)
    })
    .await;
    let account_resp = match account_res {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "enabled": true, "error": e})),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "enabled": true, "error": e.to_string()})),
            )
                .into_response();
        }
    };
    let (registered, balance_units, faucet_claimed) = match account_resp {
        arcanet_p2p::ledger_protocol::LedgerResponse::Account {
            registered,
            balance_units,
            faucet_claimed,
            ..
        } => (registered, balance_units, faucet_claimed),
        arcanet_p2p::ledger_protocol::LedgerResponse::Error { message } => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "enabled": true, "error": message})),
            )
                .into_response();
        }
        other => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "enabled": true, "error": format!("unexpected ledger response: {other:?}")})),
            )
                .into_response();
        }
    };
    let details_res = tokio::task::spawn_blocking(|| {
        arcanet_p2p::send_ledger_command(
            arcanet_p2p::ledger_protocol::LedgerRequest::QueryDetails { peer: None },
        )
    })
    .await;
    let price_units = match details_res {
        Ok(Ok(arcanet_p2p::ledger_protocol::LedgerResponse::Details {
            download_price_units,
            ..
        })) => download_price_units,
        // Fallback to testnet default (1 ARC) when connected to an older relay.
        _ => 100_000_000,
    };
    Json(json!({
        "ok": true,
        "enabled": true,
        "registered": registered,
        "balance_units": balance_units,
        "price_units": price_units,
        "affordable": registered && balance_units >= price_units,
        "faucet_claimed": faucet_claimed || config.ledger.faucet_claimed,
    }))
    .into_response()
}

pub fn router_with_control(config_path: PathBuf, control: Option<DaemonControl>) -> Router {
    let state = Arc::new(ApiState {
        config_path,
        control,
    });
    Router::new()
        .route("/api/v1/status", get(status))
        .route("/api/v1/diagnostics", get(diagnostics))
        .route("/api/v1/events", get(events))
        .route("/api/v1/library", get(library))
        .route("/api/v1/lookup", get(lookup))
        .route("/api/v1/config", get(get_config).put(put_config))
        .route("/api/v1/tasks/download", post(task_download))
        .route("/api/v1/tasks/upload", post(task_upload))
        .route("/api/v1/tasks/import", post(task_import))
        .route("/api/v1/tasks/rebalance", post(task_rebalance))
        .route("/api/v1/ledger/account", get(ledger_account))
        .route("/api/v1/ledger/details", get(ledger_details))
        .route("/api/v1/ledger/quote", get(ledger_quote))
        .route("/api/v1/ledger/faucet", post(ledger_faucet))
        .route("/api/v1/ledger/checkpoint", get(ledger_checkpoint))
        .route("/api/v1/ledger/history", get(ledger_history))
        .route("/api/v1/ledger/reset", post(ledger_reset))
        .route("/api/v1/ledger/transfer", post(ledger_transfer))
        .with_state(state)
}

pub fn router(config_path: PathBuf) -> Router {
    router_with_control(config_path, None)
}

async fn serve_with_control(config_path: PathBuf, control: Option<DaemonControl>) -> Result<()> {
    let (config, _) = Config::load(Some(&config_path))?;
    let addr: SocketAddr = config
        .api
        .bind
        .parse()
        .with_context(|| format!("invalid api.bind {}", config.api.bind))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("无法绑定本地 API {addr}"))?;
    info!("[API] 本地 API 监听 http://{addr}");
    axum::serve(listener, router_with_control(config_path, control))
        .await
        .context("本地 API 服务异常退出")?;
    Ok(())
}

/// Serves the local API until cancelled by the caller (intended to be spawned in background).
pub async fn serve(config_path: PathBuf) -> Result<()> {
    serve_with_control(config_path, None).await
}

/// Spawn the API server in the background; logs a warning if binding fails.
pub fn spawn(config_path: PathBuf) {
    tokio::spawn(async move {
        if let Err(e) = serve(config_path).await {
            warn!("[API] {}", e);
        }
    });
}

/// Spawn the API server with a live daemon status/task channel.
pub fn spawn_with_control(config_path: PathBuf, control: DaemonControl) {
    tokio::spawn(async move {
        if let Err(e) = serve_with_control(config_path, Some(control)).await {
            warn!("[API] {}", e);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcanet_core::{encode_book, BookMetadata, SourceRef};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::mpsc::unbounded_channel,
    };

    struct TestServer {
        addr: SocketAddr,
        _handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self._handle.abort();
        }
    }

    async fn start_server(config_path: PathBuf, control: Option<DaemonControl>) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_control(config_path, control);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestServer {
            addr,
            _handle: handle,
        }
    }

    fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
            let size_hex = std::str::from_utf8(&data[..pos]).unwrap().trim();
            let size_hex = size_hex.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
            data = &data[pos + 2..];
            if size == 0 {
                break;
            }
            out.extend_from_slice(&data[..size]);
            data = &data[size + 2..];
        }
        out
    }

    async fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let payload = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
        );
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(payload);
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("valid HTTP response");
        let headers = String::from_utf8_lossy(&raw[..split]).to_string();
        let status_code = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("HTTP status code");
        let body_bytes = &raw[split + 4..];
        let decoded = if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            decode_chunked(body_bytes)
        } else {
            body_bytes.to_vec()
        };
        (status_code, String::from_utf8_lossy(&decoded).to_string())
    }

    fn write_sample_config(dir: &Path) -> (PathBuf, Config) {
        let config_path = dir.join("config.toml");
        let mut cfg = Config::default();
        cfg.identity.data_dir = dir.join("data");
        cfg.save(&config_path).unwrap();
        (config_path, cfg)
    }

    fn write_sample_manifest(
        manifest_dir: &Path,
        content: &[u8],
        title: &str,
        author: &str,
        original_filename: &str,
        format: &str,
        duxiu_ssid: Option<&str>,
        aacid: Option<&str>,
    ) -> (PathBuf, ManifestEnvelope) {
        fs::create_dir_all(manifest_dir).unwrap();
        let encoded = encode_book(content).unwrap();
        let sources = match aacid {
            Some(id) => vec![SourceRef {
                source: "annas_archive/upload_files".into(),
                aacid: Some(id.to_string()),
                filepath: Some(format!("books/{original_filename}")),
                md5: Some(encoded.md5.clone()),
                filesize: Some(content.len() as u64),
            }],
            None => Vec::new(),
        };
        let metadata = BookMetadata {
            title: title.to_string(),
            author: author.to_string(),
            md5: Some(encoded.md5.clone()),
            sha256: Some(encoded.sha256.clone()),
            duxiu_ssid: duxiu_ssid.map(str::to_string),
            format: Some(format.to_string()),
            original_filename: Some(original_filename.to_string()),
            sources,
        };
        let env = ManifestEnvelope::new(encoded.manifest, metadata).unwrap();
        let path = manifest_dir.join(format!("{}.json", env.core.book_id));
        fs::write(&path, env.to_json().unwrap()).unwrap();
        (path, env)
    }

    #[tokio::test]
    async fn status_and_diagnostics_reflect_identity_and_daemon_stats() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, cfg) = write_sample_config(dir.path());
        fs::create_dir_all(&cfg.identity.data_dir).unwrap();
        let kp = Keypair::generate_ed25519();
        let expected_peer = PeerId::from(kp.public()).to_string();
        fs::write(
            cfg.identity.data_dir.join("identity.key"),
            kp.to_protobuf_encoding().unwrap(),
        )
        .unwrap();

        // Without daemon control
        let srv = start_server(config_path.clone(), None).await;
        let (code, body) = http_request(srv.addr, "GET", "/api/v1/status", None).await;
        assert_eq!(code, 200);
        let status_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status_json["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(status_json["peer_id"], expected_peer);
        assert_eq!(status_json["daemon"]["running"], false);
        assert_eq!(status_json["vault"]["exists"], false);

        let (diag_code, diag_body) =
            http_request(srv.addr, "GET", "/api/v1/diagnostics", None).await;
        assert_eq!(diag_code, 200);
        let diag_json: serde_json::Value = serde_json::from_str(&diag_body).unwrap();
        assert_eq!(diag_json["peer_id"], expected_peer);
        assert!(diag_json.get("daemon").is_none());

        // With daemon control and cached vault stats
        let (tx, _rx) = unbounded_channel();
        let control = DaemonControl {
            status: Arc::new(Mutex::new(DaemonStatus {
                running: true,
                peer_id: expected_peer.clone(),
                online_peers: 3,
                online_relays: 1,
                vault_chunk_count: Some(16),
                vault_usage_bytes: Some(65536),
                ..DaemonStatus::default()
            })),
            task_tx: tx,
        };
        let srv2 = start_server(config_path, Some(control)).await;
        let (code2, body2) = http_request(srv2.addr, "GET", "/api/v1/status", None).await;
        assert_eq!(code2, 200);
        let json2: serde_json::Value = serde_json::from_str(&body2).unwrap();
        assert_eq!(json2["daemon"]["running"], true);
        assert_eq!(json2["daemon"]["online_peers"], 3);
        assert_eq!(json2["daemon"]["online_relays"], 1);
        assert_eq!(json2["vault"]["chunk_count"], 16);
        assert_eq!(json2["vault"]["usage_bytes"], 65536);
    }

    #[tokio::test]
    async fn config_get_and_put_validate_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, mut cfg) = write_sample_config(dir.path());
        let srv = start_server(config_path, None).await;

        let (code, body) = http_request(srv.addr, "GET", "/api/v1/config", None).await;
        assert_eq!(code, 200);
        let initial: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(initial["config"]["tasks"]["max_file_size_mb"], 0);

        cfg.tasks.max_file_size_mb = 64;
        cfg.volunteer.display_name = "Alice".into();
        let put_body = serde_json::to_string(&cfg).unwrap();
        let (put_code, put_resp) =
            http_request(srv.addr, "PUT", "/api/v1/config", Some(&put_body)).await;
        assert_eq!(put_code, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&put_resp).unwrap()["ok"], true);

        let (get2_code, get2_body) = http_request(srv.addr, "GET", "/api/v1/config", None).await;
        assert_eq!(get2_code, 200);
        let updated: serde_json::Value = serde_json::from_str(&get2_body).unwrap();
        assert_eq!(updated["config"]["tasks"]["max_file_size_mb"], 64);
        assert_eq!(updated["config"]["volunteer"]["display_name"], "Alice");

        // Invalid quota (< 1 GiB) should be rejected with 400
        cfg.network.quota_bytes = 1024;
        let bad_body = serde_json::to_string(&cfg).unwrap();
        let (bad_code, _) =
            http_request(srv.addr, "PUT", "/api/v1/config", Some(&bad_body)).await;
        assert_eq!(bad_code, 400);
    }

    #[tokio::test]
    async fn library_and_lookup_support_all_identifiers_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, cfg) = write_sample_config(dir.path());
        let manifest_dir = cfg.manifest_dir();

        let (_, env1) = write_sample_manifest(
            &manifest_dir,
            b"%PDF-1.4\nSample PDF content A",
            "资治通鉴",
            "司马光",
            "zizhitongjian.pdf",
            "pdf",
            Some("12345678"),
            Some("aacid__upload_files_test__001"),
        );
        let (_, env2) = write_sample_manifest(
            &manifest_dir,
            b"Plain text book content B",
            "Alpha Guide",
            "Tester",
            "alpha_guide.txt",
            "txt",
            None,
            None,
        );

        let srv = start_server(config_path, None).await;

        let (code, body) = http_request(srv.addr, "GET", "/api/v1/library", None).await;
        assert_eq!(code, 200);
        let lib: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lib["count"], 2);
        // Sorted by title: "Alpha Guide" before "资治通鉴"
        assert_eq!(lib["items"][0]["title"], "Alpha Guide");
        assert_eq!(lib["items"][1]["title"], "资治通鉴");

        // Filter by duxiu_ssid
        let (f_code, f_body) =
            http_request(srv.addr, "GET", "/api/v1/library?filter=12345678", None).await;
        assert_eq!(f_code, 200);
        let filtered: serde_json::Value = serde_json::from_str(&f_body).unwrap();
        assert_eq!(filtered["count"], 1);
        assert_eq!(filtered["items"][0]["original_filename"], "zizhitongjian.pdf");

        // Lookup by md5:<hex>, bare md5, aacid, duxiu, and book prefix
        let md5_1 = env1.metadata.md5.as_ref().unwrap();
        let (c1, b1) =
            http_request(srv.addr, "GET", &format!("/api/v1/lookup?q=md5:{md5_1}"), None).await;
        assert_eq!(c1, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b1).unwrap()["count"], 1);

        let (c2, b2) =
            http_request(srv.addr, "GET", &format!("/api/v1/lookup?q={md5_1}"), None).await;
        assert_eq!(c2, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b2).unwrap()["count"], 1);

        let (c3, b3) = http_request(
            srv.addr,
            "GET",
            "/api/v1/lookup?q=aacid:aacid__upload_files_test__001",
            None,
        )
        .await;
        assert_eq!(c3, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b3).unwrap()["count"], 1);

        let (c4, b4) =
            http_request(srv.addr, "GET", "/api/v1/lookup?q=duxiu:12345678", None).await;
        assert_eq!(c4, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b4).unwrap()["count"], 1);

        let book_prefix = &env2.core.book_id[..12];
        let (c5, b5) = http_request(
            srv.addr,
            "GET",
            &format!("/api/v1/lookup?q=book:{book_prefix}"),
            None,
        )
        .await;
        assert_eq!(c5, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b5).unwrap()["count"], 1);

        // Validation errors
        let (missing_q, _) = http_request(srv.addr, "GET", "/api/v1/lookup", None).await;
        assert_eq!(missing_q, 400);
        let (bad_duxiu, _) =
            http_request(srv.addr, "GET", "/api/v1/lookup?q=duxiu:abc", None).await;
        assert_eq!(bad_duxiu, 400);
        let (bad_q, _) = http_request(srv.addr, "GET", "/api/v1/lookup?q=hi", None).await;
        assert_eq!(bad_q, 400);
    }

    #[tokio::test]
    async fn task_endpoints_queue_tasks_and_enforce_single_flight() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, _) = write_sample_config(dir.path());

        // Without daemon control -> 503
        let srv_no_ctrl = start_server(config_path.clone(), None).await;
        let (unavail_code, _) = http_request(
            srv_no_ctrl.addr,
            "POST",
            "/api/v1/tasks/rebalance",
            Some("{}"),
        )
        .await;
        assert_eq!(unavail_code, 503);

        // Prepare sample files for upload & import
        let file1 = dir.path().join("book1.txt");
        let file2 = dir.path().join("book2.txt");
        fs::write(&file1, b"hello arcanet 1").unwrap();
        fs::write(&file2, b"hello arcanet 2").unwrap();
        let pack_dir = dir.path().join("pack");
        fs::create_dir_all(&pack_dir).unwrap();

        let (tx, mut rx) = unbounded_channel();
        let status = Arc::new(Mutex::new(DaemonStatus {
            running: true,
            ..DaemonStatus::default()
        }));
        let srv = start_server(
            config_path,
            Some(DaemonControl {
                status: status.clone(),
                task_tx: tx,
            }),
        )
        .await;

        // Download by MD5
        let md5 = "0123456789abcdef0123456789abcdef";
        let (dl_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/download",
            Some(&format!(r#"{{"alias":"md5:{md5}"}}"#)),
        )
        .await;
        assert_eq!(dl_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::DownloadByMd5(opts) => assert_eq!(opts.md5, md5),
            other => panic!("unexpected task: {other:?}"),
        }

        // Conflict while current_task is set
        let (conflict_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/rebalance",
            Some(r#"{"dry_run":true}"#),
        )
        .await;
        assert_eq!(conflict_code, 409);

        // Clear current_task and test Download by manifest path
        status.lock().unwrap().current_task = None;
        let (dl_manifest_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/download",
            Some(r#"{"alias":"D:/manifests/test.json","output":"D:/out"}"#),
        )
        .await;
        assert_eq!(dl_manifest_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::Download(opts) => {
                assert_eq!(opts.manifest, PathBuf::from("D:/manifests/test.json"));
                assert_eq!(opts.output, PathBuf::from("D:/out"));
            }
            other => panic!("unexpected task: {other:?}"),
        }

        // Empty download alias -> 400
        status.lock().unwrap().current_task = None;
        let (bad_dl, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/download",
            Some(r#"{"alias":"   "}"#),
        )
        .await;
        assert_eq!(bad_dl, 400);

        // Upload validation errors
        status.lock().unwrap().current_task = None;
        let (empty_up, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/upload",
            Some(r#"{"files":[]}"#),
        )
        .await;
        assert_eq!(empty_up, 400);
        let missing_file = dir.path().join("does-not-exist.bin");
        let (missing_up, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/upload",
            Some(&serde_json::json!({"file": missing_file.display().to_string()}).to_string()),
        )
        .await;
        assert_eq!(missing_up, 400);

        // Upload single file (local_only = true)
        let upload_single_body = serde_json::json!({
            "file": file1.display().to_string(),
            "title": "Custom Title",
            "local_only": true
        })
        .to_string();
        let (up1_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/upload",
            Some(&upload_single_body),
        )
        .await;
        assert_eq!(up1_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::Upload(opts) => {
                assert_eq!(opts.title, "Custom Title");
                assert!(opts.local_only);
            }
            other => panic!("unexpected task: {other:?}"),
        }

        // Upload batch
        status.lock().unwrap().current_task = None;
        let upload_batch_body = serde_json::json!({
            "files": [file1.display().to_string(), file2.display().to_string()],
            "local_only": true
        })
        .to_string();
        let (up2_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/upload",
            Some(&upload_batch_body),
        )
        .await;
        assert_eq!(up2_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::UploadBatch(items) => assert_eq!(items.len(), 2),
            other => panic!("unexpected task: {other:?}"),
        }

        // Import validation error for missing path
        status.lock().unwrap().current_task = None;
        let missing_pack = dir.path().join("missing-pack");
        let (bad_imp, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/import",
            Some(&serde_json::json!({"path": missing_pack.display().to_string()}).to_string()),
        )
        .await;
        assert_eq!(bad_imp, 400);

        // Import (dry_run overrides share to false)
        let import_body = serde_json::json!({
            "path": pack_dir.display().to_string(),
            "dry_run": true,
            "share": true,
            "limit": 5
        })
        .to_string();
        let (imp_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/import",
            Some(&import_body),
        )
        .await;
        assert_eq!(imp_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::Import(opts) => {
                assert!(opts.import.dry_run);
                assert!(!opts.share);
                assert_eq!(opts.import.limit, Some(5));
            }
            other => panic!("unexpected task: {other:?}"),
        }

        // Rebalance
        status.lock().unwrap().current_task = None;
        let (reb_code, _) = http_request(
            srv.addr,
            "POST",
            "/api/v1/tasks/rebalance",
            Some(r#"{"dry_run":true}"#),
        )
        .await;
        assert_eq!(reb_code, 202);
        match rx.try_recv().unwrap() {
            PeerTask::Rebalance(opts) => assert!(opts.dry_run),
            other => panic!("unexpected task: {other:?}"),
        }
    }

    #[tokio::test]
    async fn events_endpoint_streams_sse_status_event() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, _) = write_sample_config(dir.path());
        let srv = start_server(config_path, None).await;

        let mut stream = TcpStream::connect(srv.addr).await.unwrap();
        let req = format!(
            "GET /api/v1/events HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\n\r\n",
            srv.addr
        );
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let deadline = tokio::time::timeout(Duration::from_secs(3), async {
            let mut tmp = [0u8; 2048];
            loop {
                let n = stream.read(&mut tmp).await.unwrap();
                assert!(n > 0, "SSE stream closed before emitting event");
                buf.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&buf);
                if text.contains("event: status") && text.contains("data: ") && text.contains("\"version\"") {
                    return text.to_string();
                }
            }
        })
        .await
        .expect("timed out waiting for SSE status event");

        assert!(deadline.contains("200 OK"));
        assert!(deadline.contains(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn ledger_quote_reflects_disabled_ledger_config() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, _) = write_sample_config(dir.path());
        let srv = start_server(config_path, None).await;

        let (code, body) = http_request(srv.addr, "GET", "/api/v1/ledger/quote", None).await;
        assert_eq!(code, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["enabled"], false);
        assert_eq!(json["affordable"], true);
        assert_eq!(json["price_units"], 0);
    }
}
