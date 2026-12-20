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
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use arcanet_config::Config;
use arcanet_core::ManifestEnvelope;
use arcanet_storage::Vault;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{sse::Event, sse::Sse, IntoResponse},
    routing::get,
    Json, Router,
};
use futures::Stream;
use libp2p::{identity::Keypair, PeerId};
use serde_json::json;
use tracing::{info, warn};

#[derive(Clone)]
pub struct ApiState {
    pub config_path: PathBuf,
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

fn snapshot(config: &Config, config_path: &Path) -> serde_json::Value {
    let data_dir = config.identity.data_dir.clone();
    let manifest_dir = config.manifest_dir();
    let peer_id = peer_id_of(&data_dir);
    let vault_root = data_dir.join("vault");
    let (vault_exists, chunk_count, usage_bytes, quota_bytes) = if vault_root.is_dir() {
        match Vault::open(&vault_root, config.network.quota_bytes) {
            Ok(v) => (
                true,
                v.chunk_count().unwrap_or(0),
                v.usage_bytes().unwrap_or(0),
                v.quota_bytes(),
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

async fn status(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    match load_config(&state) {
        Ok((config, path)) => Json(snapshot(&config, &path)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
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
                "{}\n{}\n{}\n{}\n{}",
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
        Ok((config, path)) => Json(snapshot(&config, &path)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn events(
    State(state): State<Arc<ApiState>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let stream = futures::stream::unfold(state, |state| async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let payload = match load_config(&state) {
            Ok((config, path)) => {
                serde_json::to_string(&snapshot(&config, &path)).unwrap_or_else(|_| "{}".into())
            }
            Err(_) => "{}".into(),
        };
        Some((Ok(Event::default().event("status").data(payload)), state))
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

pub fn router(config_path: PathBuf) -> Router {
    let state = Arc::new(ApiState { config_path });
    Router::new()
        .route("/api/v1/status", get(status))
        .route("/api/v1/diagnostics", get(diagnostics))
        .route("/api/v1/events", get(events))
        .route("/api/v1/library", get(library))
        .route("/api/v1/lookup", get(lookup))
        .route("/api/v1/config", get(get_config).put(put_config))
        .with_state(state)
}

/// Serves the local API until cancelled by the caller (intended to be spawned in background).
pub async fn serve(config_path: PathBuf) -> Result<()> {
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
    axum::serve(listener, router(config_path))
        .await
        .context("本地 API 服务异常退出")?;
    Ok(())
}

/// Spawn the API server in the background; logs a warning if binding fails.
pub fn spawn(config_path: PathBuf) {
    tokio::spawn(async move {
        if let Err(e) = serve(config_path).await {
            warn!("[API] {}", e);
        }
    });
}
