//! Arca Credit (ARC) relay ledger handlers and peer inventory/manifest sync.

use crate::ledger_protocol::{self, DownloadTicket, LedgerBehaviour, LedgerRequest, LedgerResponse};
use crate::peer::is_chunk_filename;
use crate::types::short_id;
use arcanet_core::ManifestEnvelope;
use arcanet_storage::Vault;
use libp2p::{
    identity::Keypair,
    multiaddr::Protocol,
    request_response::OutboundRequestId,
    swarm::{NetworkBehaviour, Swarm},
    Multiaddr, PeerId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

pub struct LedgerCommand {
    pub request: LedgerRequest,
    pub reply: std::sync::mpsc::Sender<LedgerResponse>,
}

pub(crate) static LEDGER_COMMAND_TX: OnceLock<Mutex<std::sync::mpsc::Sender<LedgerCommand>>> = OnceLock::new();

/// Send a ledger request through the running peer node to its connected relay.
/// Intended for local API/CLI/GUI integration.
pub fn send_ledger_command(request: LedgerRequest) -> Result<LedgerResponse, String> {
    let tx = LEDGER_COMMAND_TX.get().ok_or("ledger client not running")?;
    let tx = tx
        .lock()
        .map_err(|_| "ledger command lock poisoned")?
        .clone();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    tx.send(LedgerCommand {
        request,
        reply: reply_tx,
    })
    .map_err(|_| "ledger client channel closed".to_string())?;
    reply_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|_| "ledger request timed out".to_string())
}

/// Verify the relay Ed25519 signature carried by a Checkpoint response.
pub fn verify_checkpoint_signature(response: &LedgerResponse) -> bool {
    let LedgerResponse::Checkpoint {
        network_id,
        genesis_hash,
        seq,
        hash,
        relay,
        relay_signature,
    } = response
    else {
        return false;
    };
    let Ok(relay_peer) = relay.parse::<PeerId>() else {
        return false;
    };
    let Some(public_key) = peer_public_key(&relay_peer) else {
        return false;
    };
    let payload = crate::ledger_protocol::checkpoint_payload(network_id, genesis_hash, *seq, hash);
    public_key.verify(&payload, relay_signature)
}

pub(crate) fn sign_checkpoint_response(
    response: LedgerResponse,
    keypair: &Keypair,
    relay_peer: &PeerId,
) -> LedgerResponse {
    match response {
        LedgerResponse::Checkpoint {
            network_id,
            genesis_hash,
            seq,
            hash,
            ..
        } => {
            let payload =
                crate::ledger_protocol::checkpoint_payload(&network_id, &genesis_hash, seq, &hash);
            LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq,
                hash,
                relay: relay_peer.to_string(),
                relay_signature: keypair.sign(&payload).unwrap_or_default(),
            }
        }
        other => other,
    }
}

pub(crate) fn sign_relay_ledger_response(
    response: LedgerResponse,
    keypair: &Keypair,
    relay_peer: &PeerId,
) -> LedgerResponse {
    match sign_checkpoint_response(response, keypair, relay_peer) {
        LedgerResponse::DownloadOpened {
            download_id,
            price_units,
            ticket: Some(mut ticket),
        } => {
            ticket.relay = relay_peer.to_string();
            let payload = ledger_protocol::download_ticket_payload(
                &ticket.download_id,
                &ticket.buyer,
                &ticket.manifest_id,
                &ticket.relay,
                ticket.expires_unix,
            );
            ticket.relay_signature = keypair.sign(&payload).unwrap_or_default();
            LedgerResponse::DownloadOpened {
                download_id,
                price_units,
                ticket: Some(ticket),
            }
        }
        LedgerResponse::Snapshot {
            network_id,
            genesis_hash,
            seq,
            checkpoint_hash,
            state_json,
            ..
        } => {
            let state_blake3 = blake3::hash(&state_json).to_hex().to_string();
            let payload = ledger_protocol::snapshot_payload(
                &network_id,
                &genesis_hash,
                seq,
                &checkpoint_hash,
                &state_blake3,
            );
            LedgerResponse::Snapshot {
                primary_relay: relay_peer.to_string(),
                network_id,
                genesis_hash,
                seq,
                checkpoint_hash,
                state_json,
                relay_signature: keypair.sign(&payload).unwrap_or_default(),
            }
        }
        other => other,
    }
}

/// Pick the connected ledger relay, preferring `primary` when connected so
/// mutations land on the authoritative primary relay before falling back to
/// another connected bootstrap relay (e.g. a read-only mirror).
pub(crate) fn select_ledger_relay<B: NetworkBehaviour>(
    bootstraps: &[Multiaddr],
    swarm: &Swarm<B>,
    primary: Option<PeerId>,
) -> Option<PeerId> {
    let local = *swarm.local_peer_id();
    if let Some(primary_id) = primary {
        if primary_id != local && swarm.is_connected(&primary_id) {
            return Some(primary_id);
        }
    }
    bootstraps
        .iter()
        .filter_map(|addr| match addr.iter().last() {
            Some(Protocol::P2p(id)) if id != local => Some(id),
            _ => None,
        })
        .find(|id| swarm.is_connected(id))
}

pub(crate) fn is_readonly_mirror_blocked(request: &LedgerRequest) -> bool {
    !matches!(
        request,
        LedgerRequest::QueryAccount
            | LedgerRequest::QueryAccountOf { .. }
            | LedgerRequest::QueryCheckpoint
            | LedgerRequest::QueryHistory { .. }
            | LedgerRequest::QueryDetails { .. }
            | LedgerRequest::SyncSnapshot { .. }
    )
}

pub(crate) fn verify_and_apply_snapshot(
    response: &LedgerResponse,
    expected_primary: &PeerId,
    ledger_path: &Path,
) -> Result<Option<arcanet_ledger::LedgerEngine>, String> {
    match response {
        LedgerResponse::Ok { .. } => Ok(None),
        LedgerResponse::Snapshot {
            primary_relay,
            network_id,
            genesis_hash,
            seq,
            checkpoint_hash,
            state_json,
            relay_signature,
        } => {
            let signer = primary_relay
                .parse::<PeerId>()
                .map_err(|_| "invalid primary relay peer id in snapshot".to_string())?;
            if &signer != expected_primary {
                return Err("snapshot signer mismatch".into());
            }
            let public_key = peer_public_key(&signer)
                .ok_or_else(|| "unsupported primary relay key in snapshot".to_string())?;
            let state_blake3 = blake3::hash(state_json).to_hex().to_string();
            let payload = ledger_protocol::snapshot_payload(
                network_id,
                genesis_hash,
                *seq,
                checkpoint_hash,
                &state_blake3,
            );
            if !public_key.verify(&payload, relay_signature) {
                return Err("invalid primary relay signature on ledger snapshot".into());
            }
            let engine: arcanet_ledger::LedgerEngine = serde_json::from_slice(state_json)
                .map_err(|e| format!("corrupt ledger snapshot json: {e}"))?;
            if engine.network_id != *network_id
                || engine.genesis_hash != *genesis_hash
                || engine.event_count() != *seq
                || engine.checkpoint_hash() != *checkpoint_hash
            {
                return Err("ledger snapshot metadata does not match engine state".into());
            }
            engine.save(ledger_path)?;
            Ok(Some(engine))
        }
        LedgerResponse::Error { message } => Err(message.clone()),
        other => Err(format!("unexpected snapshot response: {other:?}")),
    }
}

pub(crate) fn verify_download_voucher(
    voucher: &[u8],
    requester: &PeerId,
    trusted_relays: &HashSet<PeerId>,
    now_unix: u64,
) -> Result<(), String> {
    if voucher.is_empty() {
        return Err("missing payment voucher".into());
    }
    let ticket: DownloadTicket = cbor4ii::serde::from_slice(voucher)
        .map_err(|_| "invalid payment voucher encoding".to_string())?;
    if ticket.buyer != requester.to_string() {
        return Err("voucher buyer mismatch".into());
    }
    if now_unix > ticket.expires_unix.saturating_add(60) {
        return Err("payment voucher expired".into());
    }
    let relay_peer = ticket
        .relay
        .parse::<PeerId>()
        .map_err(|_| "invalid relay peer id in voucher".to_string())?;
    if !trusted_relays.is_empty() && !trusted_relays.contains(&relay_peer) {
        return Err("untrusted relay in payment voucher".into());
    }
    let public_key =
        peer_public_key(&relay_peer).ok_or_else(|| "unsupported relay key in voucher".to_string())?;
    let payload = ledger_protocol::download_ticket_payload(
        &ticket.download_id,
        &ticket.buyer,
        &ticket.manifest_id,
        &ticket.relay,
        ticket.expires_unix,
    );
    if !public_key.verify(&payload, &ticket.relay_signature) {
        return Err("invalid relay signature in payment voucher".into());
    }
    Ok(())
}

pub(crate) const SUBCHUNK_SIZE: usize = 4096;
pub(crate) const MAX_CACHED_MERKLE_ROOTS: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubchunkMerkleProof {
    pub leaf_index: usize,
    pub total_leaves: usize,
    pub siblings: Vec<([u8; 32], bool)>,
}

fn merkle_hash_leaf(data: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[0x00]);
    hasher.update(data);
    *hasher.finalize().as_bytes()
}

fn merkle_hash_node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[0x01]);
    hasher.update(left);
    hasher.update(right);
    *hasher.finalize().as_bytes()
}

pub(crate) fn compute_subchunk_merkle_root(chunk: &[u8]) -> [u8; 32] {
    let mut level: Vec<[u8; 32]> = if chunk.is_empty() {
        vec![merkle_hash_leaf(&[])]
    } else {
        chunk.chunks(SUBCHUNK_SIZE).map(merkle_hash_leaf).collect()
    };
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            if pair.len() == 2 {
                next.push(merkle_hash_node(&pair[0], &pair[1]));
            } else {
                next.push(pair[0]);
            }
        }
        level = next;
    }
    level[0]
}

pub(crate) fn build_subchunk_merkle_proof(chunk: &[u8], nonce: u64) -> (Vec<u8>, Vec<u8>) {
    let leaves: Vec<&[u8]> = if chunk.is_empty() {
        vec![&[][..]]
    } else {
        chunk.chunks(SUBCHUNK_SIZE).collect()
    };
    let total_leaves = leaves.len();
    let leaf_index = (nonce as usize) % total_leaves;
    let leaf_data = leaves[leaf_index].to_vec();
    let mut level: Vec<[u8; 32]> = leaves.iter().map(|c| merkle_hash_leaf(c)).collect();
    let mut idx = leaf_index;
    let mut siblings = Vec::new();
    while level.len() > 1 {
        if idx % 2 == 0 {
            if idx + 1 < level.len() {
                siblings.push((level[idx + 1], true));
            }
        } else {
            siblings.push((level[idx - 1], false));
        }
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            if pair.len() == 2 {
                next.push(merkle_hash_node(&pair[0], &pair[1]));
            } else {
                next.push(pair[0]);
            }
        }
        level = next;
        idx /= 2;
    }
    let proof = SubchunkMerkleProof {
        leaf_index,
        total_leaves,
        siblings,
    };
    let proof_bytes = cbor4ii::serde::to_vec(Vec::new(), &proof).unwrap_or_default();
    (leaf_data, proof_bytes)
}

pub(crate) fn verify_subchunk_merkle_proof(
    leaf_data: &[u8],
    proof_bytes: &[u8],
    nonce: u64,
    expected_root: &[u8; 32],
) -> bool {
    if leaf_data.len() > SUBCHUNK_SIZE || proof_bytes.is_empty() {
        return false;
    }
    let Ok(proof) = cbor4ii::serde::from_slice::<SubchunkMerkleProof>(proof_bytes) else {
        return false;
    };
    if proof.total_leaves == 0 || proof.leaf_index != (nonce as usize) % proof.total_leaves {
        return false;
    }
    let mut idx = proof.leaf_index;
    let mut len = proof.total_leaves;
    let mut sib_iter = proof.siblings.iter();
    let mut cur = merkle_hash_leaf(leaf_data);
    while len > 1 {
        if idx % 2 == 0 {
            if idx + 1 < len {
                let Some((sib, is_right)) = sib_iter.next() else {
                    return false;
                };
                if !*is_right {
                    return false;
                }
                cur = merkle_hash_node(&cur, sib);
            }
        } else {
            let Some((sib, is_right)) = sib_iter.next() else {
                return false;
            };
            if *is_right {
                return false;
            }
            cur = merkle_hash_node(sib, &cur);
        }
        idx /= 2;
        len = len.div_ceil(2);
    }
    sib_iter.next().is_none() && &cur == expected_root
}

pub(crate) fn collect_legacy_ledger_inventory(
    manifest_dir: &Path,
    vault: &Vault,
) -> Vec<arcanet_ledger::InventoryEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&text) else {
            continue;
        };
        for stripe in &envelope.core.stripes {
            for chunk_id in stripe {
                if out.len() >= 1024 {
                    return out;
                }
                if !seen.insert(chunk_id.clone()) {
                    continue;
                }
                if vault.contains(chunk_id).unwrap_or(false) {
                    out.push(arcanet_ledger::InventoryEntry {
                        manifest_id: envelope.manifest_id.clone(),
                        chunk_id: chunk_id.clone(),
                        bytes: 0,
                    });
                }
            }
        }
    }
    out
}

pub(crate) fn inventory_protocol_incompatible(error: &str) -> bool {
    error.contains("Eof")
        || error.contains("enum")
        || error.contains("unknown variant")
        || error.contains("Failed to decode")
}

/// Number of chunk ids per streaming inventory batch (256 KiB payload).
const INVENTORY_BATCH_CHUNKS: usize = 8192;

/// Lazily walks vault buckets and emits raw 32-byte chunk digests, so a large
/// local library can be reported to the relay without loading all chunk ids
/// into memory.
pub(crate) struct VaultInventoryFeed {
    buckets: Vec<PathBuf>,
    next_bucket: usize,
    current: Option<fs::ReadDir>,
    exhausted: bool,
}

impl VaultInventoryFeed {
    fn new(vault: &Vault) -> Self {
        let mut buckets = Vec::new();
        if let Ok(rd) = fs::read_dir(vault.root()) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let valid = entry.file_name().to_str().is_some_and(|name| {
                    name.len() == 2
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                });
                if valid {
                    buckets.push(path);
                }
            }
        }
        buckets.sort();
        let exhausted = buckets.is_empty();
        Self {
            buckets,
            next_bucket: 0,
            current: None,
            exhausted,
        }
    }

    fn fill(&mut self, out: &mut Vec<u8>, limit: usize) -> usize {
        let mut added = 0usize;
        while added < limit {
            if self.current.is_none() {
                let Some(path) = self.buckets.get(self.next_bucket) else {
                    self.exhausted = true;
                    break;
                };
                self.next_bucket += 1;
                self.current = fs::read_dir(path).ok();
                if self.current.is_none() {
                    continue;
                }
            }
            let mut bucket_done = false;
            while added < limit {
                let Some(entry) = self.current.as_mut().and_then(|rd| rd.next()) else {
                    bucket_done = true;
                    break;
                };
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_chunk_filename(name) {
                    if let Some(bytes) = arcanet_ledger::decode_chunk_id_bytes(name) {
                        out.extend_from_slice(&bytes);
                        added += 1;
                    }
                }
            }
            if bucket_done {
                self.current = None;
            }
        }
        if added < limit {
            self.exhausted = true;
        }
        added
    }
}

pub(crate) struct InventoryUpload {
    pub(crate) sync_id: u64,
    pub(crate) next_seq: u64,
    pub(crate) feed: VaultInventoryFeed,
    pub(crate) in_flight: Option<OutboundRequestId>,
    pub(crate) awaiting_final: bool,
    pub(crate) sent_chunks: u64,
    pub(crate) sent_batches: u64,
    pub(crate) started: Instant,
    /// Vault (chunk_count, usage_bytes) snapshot when this scan started.
    pub(crate) vault_stats: (usize, u64),
}

impl InventoryUpload {
    pub(crate) fn new(vault: &Vault, vault_stats: (usize, u64)) -> Self {
        let sync_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            | 1;
        Self {
            sync_id,
            next_seq: 0,
            feed: VaultInventoryFeed::new(vault),
            in_flight: None,
            awaiting_final: false,
            sent_chunks: 0,
            sent_batches: 0,
            started: Instant::now(),
            vault_stats,
        }
    }

    pub(crate) fn build_batch(&mut self) -> (Vec<u8>, bool) {
        let mut data = Vec::with_capacity(INVENTORY_BATCH_CHUNKS * 32);
        let count = self.feed.fill(&mut data, INVENTORY_BATCH_CHUNKS);
        self.sent_chunks += count as u64;
        self.sent_batches += 1;
        let done = self.feed.exhausted || count < INVENTORY_BATCH_CHUNKS;
        (data, done)
    }
}

pub(crate) fn send_ledger_manifest_registrations(
    ledger: &mut LedgerBehaviour,
    relay: PeerId,
    manifest_dir: &Path,
    seen_files: &mut HashSet<String>,
    max_requests: usize,
) -> usize {
    if max_requests == 0 {
        return 0;
    }
    let Ok(rd) = fs::read_dir(manifest_dir) else {
        return 0;
    };
    let mut requests = 0usize;
    let mut batch: Vec<ledger_protocol::ManifestRegistration> = Vec::new();
    let mut chunk_total = 0usize;
    for entry in rd.flatten() {
        if requests >= max_requests {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(file_key) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if seen_files.contains(&file_key) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            seen_files.insert(file_key);
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&text) else {
            seen_files.insert(file_key);
            continue;
        };
        let mut seen = HashSet::new();
        let mut chunks = Vec::new();
        for stripe in &envelope.core.stripes {
            for chunk_id in stripe {
                if seen.insert(chunk_id.clone()) {
                    chunks.push(chunk_id.clone());
                }
                if chunks.len() >= 8192 {
                    break;
                }
            }
            if chunks.len() >= 8192 {
                break;
            }
        }
        if chunks.is_empty() || envelope.core.original_size == 0 {
            seen_files.insert(file_key);
            continue;
        }
        let chunks_len = chunks.len();
        if !batch.is_empty() && (batch.len() >= 32 || chunk_total + chunks_len > 2048) {
            let _ = ledger.send_request(
                &relay,
                LedgerRequest::RegisterManifests {
                    manifests: std::mem::take(&mut batch),
                },
            );
            requests += 1;
            chunk_total = 0;
            if requests >= max_requests {
                // Re-process this manifest on the next call.
                break;
            }
        }
        seen_files.insert(file_key);
        chunk_total += chunks_len;
        batch.push(ledger_protocol::ManifestRegistration {
            manifest_id: envelope.manifest_id,
            book_id: envelope.core.book_id,
            md5: envelope.metadata.md5.unwrap_or_default(),
            original_size: envelope.core.original_size,
            chunks,
        });
    }
    if requests < max_requests && !batch.is_empty() {
        let _ = ledger.send_request(
            &relay,
            LedgerRequest::RegisterManifests { manifests: batch },
        );
        requests += 1;
    }
    requests
}

/// Deduplicate `(book_id, md5)` import-claim pairs while preserving insertion
/// order and keeping a non-empty MD5 if the same book is queued more than once.
pub(crate) fn dedup_import_claims(
    items: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut order: Vec<String> = Vec::new();
    let mut md5_by_book: HashMap<String, String> = HashMap::new();
    for (raw_book, raw_md5) in items {
        let book_id = raw_book.trim().to_string();
        if book_id.is_empty() {
            continue;
        }
        let md5 = raw_md5.trim().to_ascii_lowercase();
        match md5_by_book.get_mut(&book_id) {
            Some(existing) => {
                if existing.is_empty() && !md5.is_empty() {
                    *existing = md5;
                }
            }
            None => {
                order.push(book_id.clone());
                md5_by_book.insert(book_id, md5);
            }
        }
    }
    order
        .into_iter()
        .map(|book_id| {
            let md5 = md5_by_book.remove(&book_id).unwrap_or_default();
            (book_id, md5)
        })
        .collect()
}

/// Flush pending imported book claims (`ClaimCatalogImport` +
/// `RegisterNonCatalogBooks`) and new local manifests to the active ledger relay.
pub(crate) fn flush_ledger_import_claims(
    ledger: &mut LedgerBehaviour,
    relay: PeerId,
    manifest_dir: &Path,
    pending_claims: &mut VecDeque<(String, String)>,
    in_flight_claims: &mut HashMap<OutboundRequestId, Vec<(String, String)>>,
    manifest_reg_seen: &mut HashSet<String>,
) -> usize {
    let manifest_batches =
        send_ledger_manifest_registrations(ledger, relay, manifest_dir, manifest_reg_seen, 8);
    if manifest_batches > 0 {
        info!(
            "[Ledger] 导入/上传完成，已发送 {} 批 Manifest 自动登记（累计 {} 个文件）",
            manifest_batches,
            manifest_reg_seen.len()
        );
    }

    if pending_claims.is_empty() {
        return 0;
    }
    let books = dedup_import_claims(pending_claims.drain(..));
    if books.is_empty() {
        return 0;
    }

    let total = books.len();
    for chunk in books.chunks(5_000) {
        let chunk_vec = chunk.to_vec();
        let catalog_req = ledger.send_request(
            &relay,
            LedgerRequest::ClaimCatalogImport {
                books: chunk_vec.clone(),
            },
        );
        in_flight_claims.insert(catalog_req, chunk_vec.clone());

        let book_ids: Vec<String> = chunk_vec.iter().map(|(id, _)| id.clone()).collect();
        let demand_req = ledger.send_request(
            &relay,
            LedgerRequest::RegisterNonCatalogBooks { book_ids },
        );
        in_flight_claims.insert(demand_req, chunk_vec);
    }
    info!(
        "[Ledger] 已向中继 {} 提交 {} 本书籍的导入激励与非目录候选登记",
        relay, total
    );
    total
}

/// Apply current config-derived parameters to a loaded ledger while keeping
/// the persisted network identity/genesis intact.
pub(crate) fn apply_runtime_ledger_params(
    engine: &mut arcanet_ledger::LedgerEngine,
    params: arcanet_ledger::ArcParams,
) {
    let network_id = engine.network_id.clone();
    engine.params = params;
    engine.params.network_id = network_id;
}

pub(crate) fn resolve_data_path(data_dir: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        data_dir.join(path)
    }
}

pub(crate) fn load_catalog_snapshot(path: &Path) -> Result<arcanet_ledger::CatalogSnapshot, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let md5s: Vec<String> = match serde_json::from_str::<Vec<String>>(&text) {
        Ok(values) => values,
        Err(_) => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(String::from)
            .collect(),
    };
    Ok(arcanet_ledger::CatalogSnapshot::from_md5s(1, md5s))
}

pub(crate) fn load_manifest_registry(
    path: &Path,
) -> Result<BTreeMap<String, arcanet_ledger::LegalManifest>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

pub(crate) fn peer_public_key(peer: &PeerId) -> Option<libp2p::identity::PublicKey> {
    let bytes = peer.to_bytes();
    if bytes.len() < 2 || bytes[0] != 0 {
        return None;
    }
    let len = bytes[1] as usize;
    if len == 0 || len != bytes.len().saturating_sub(2) {
        return None;
    }
    libp2p::identity::PublicKey::try_decode_protobuf(&bytes[2..]).ok()
}

pub(crate) fn verify_buyer_ack_signature(ack: &arcanet_ledger::BuyerChunkAck) -> Result<(), String> {
    let buyer_peer = ack
        .buyer
        .parse::<PeerId>()
        .map_err(|_| "invalid buyer peer id".to_string())?;
    let public_key = peer_public_key(&buyer_peer).ok_or("buyer public key unavailable")?;
    let payload = ledger_protocol::buyer_ack_payload(
        &ack.download_id,
        &ack.buyer,
        &ack.chunk_id,
        &ack.provider_id,
        ack.bytes,
    );
    if !public_key.verify(&payload, &ack.buyer_signature) {
        return Err("invalid BuyerChunkAck buyer signature".into());
    }
    Ok(())
}

pub(crate) struct PendingStorageChallenge {
    pub(crate) peer: String,
    pub(crate) chunk_id: String,
    pub(crate) created: Instant,
    pub(crate) nonce: u64,
    pub(crate) expected_merkle_root: Option<[u8; 32]>,
}

fn issue_storage_challenge(
    peer_id: String,
    chunk_id: String,
    nonce: u64,
    challenges: &mut HashMap<String, PendingStorageChallenge>,
    merkle_roots: &HashMap<String, [u8; 32]>,
) -> LedgerResponse {
    let challenge_id = blake3::hash(format!("{peer_id}|{chunk_id}|{nonce}").as_bytes())
        .to_hex()
        .to_string();
    let expected_merkle_root = merkle_roots.get(&chunk_id).copied();
    let proof_mode = if expected_merkle_root.is_some() {
        "subchunk_merkle".to_string()
    } else {
        "chunk".to_string()
    };
    challenges.insert(
        challenge_id.clone(),
        PendingStorageChallenge {
            peer: peer_id,
            chunk_id: chunk_id.clone(),
            created: Instant::now(),
            nonce,
            expected_merkle_root,
        },
    );
    LedgerResponse::StorageChallenge {
        challenge_id,
        chunk_id,
        nonce,
        proof_mode,
    }
}

pub(crate) fn whitelisted_chunks_for(
    peer: &str,
    entries: &[arcanet_ledger::InventoryEntry],
    registry: &arcanet_ledger::StorageRegistry,
) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        let Some(manifest) = registry.manifest(&entry.manifest_id) else {
            continue;
        };
        if manifest.chunk_bytes_for(&entry.chunk_id, peer).is_none() {
            continue;
        }
        if !out.contains(&entry.chunk_id) {
            out.push(entry.chunk_id.clone());
        }
    }
    out
}

#[allow(dead_code)]
pub(crate) fn handle_ledger_request(
    peer: PeerId,
    request: LedgerRequest,
    engine: &mut arcanet_ledger::LedgerEngine,
    challenges: &mut HashMap<String, PendingStorageChallenge>,
    ledger_path: &Path,
) -> LedgerResponse {
    let mut merkle_roots = HashMap::new();
    handle_ledger_request_with_merkle(
        peer,
        request,
        engine,
        challenges,
        &mut merkle_roots,
        ledger_path,
    )
}

pub(crate) fn handle_ledger_request_with_merkle(
    peer: PeerId,
    request: LedgerRequest,
    engine: &mut arcanet_ledger::LedgerEngine,
    challenges: &mut HashMap<String, PendingStorageChallenge>,
    merkle_roots: &mut HashMap<String, [u8; 32]>,
    ledger_path: &Path,
) -> LedgerResponse {
    let peer_id = peer.to_string();
    let slot = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 300)
        .unwrap_or(0);
    let save =
        |engine: &arcanet_ledger::LedgerEngine| -> Result<(), String> { engine.save(ledger_path) };
    match request {
        LedgerRequest::Register => {
            if !engine.accounts.contains_key(&peer_id) {
                engine.register_account(&peer_id, false, slot);
                if let Err(e) = save(engine) {
                    return LedgerResponse::Error { message: e };
                }
            }
            LedgerResponse::Ok {
                message: "registered".into(),
            }
        }
        LedgerRequest::Heartbeat => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            engine.heartbeat(&peer_id, slot);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: "heartbeat".into(),
            }
        }
        LedgerRequest::Faucet => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let amount = engine.params.faucet_units;
            match engine.faucet(&peer_id, amount) {
                Ok(()) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: format!("faucet {amount} units"),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::QueryAccount => {
            let account = engine.accounts.get(&peer_id);
            LedgerResponse::Account {
                registered: account.is_some(),
                is_relay: account.map(|a| a.is_relay).unwrap_or(false),
                balance_units: engine.ledger.balance(&peer_id),
                online_minutes: engine.online_minutes_in_window(&peer_id, slot),
                checkpoint_hash: engine.checkpoint_hash(),
                faucet_claimed: engine.faucet_claimed.contains(&peer_id),
            }
        }
        LedgerRequest::QueryAccountOf { peer: target } => {
            let target = target.trim().to_string();
            if target.is_empty() || target.parse::<PeerId>().is_err() {
                return LedgerResponse::Error {
                    message: "invalid target peer id".into(),
                };
            }
            let account = engine.accounts.get(&target);
            LedgerResponse::Account {
                registered: account.is_some(),
                is_relay: account.map(|a| a.is_relay).unwrap_or(false),
                balance_units: engine.ledger.balance(&target),
                online_minutes: engine.online_minutes_in_window(&target, slot),
                checkpoint_hash: engine.checkpoint_hash(),
                faucet_claimed: engine.faucet_claimed.contains(&target),
            }
        }
        LedgerRequest::QueryCheckpoint => LedgerResponse::Checkpoint {
            network_id: engine.network_id.clone(),
            genesis_hash: engine.genesis_hash.clone(),
            seq: engine.event_count(),
            hash: engine.checkpoint_hash(),
            relay: String::new(),
            relay_signature: Vec::new(),
        },
        LedgerRequest::QueryHistory { peer, limit } => {
            let target = peer
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| peer_id.clone());
            if target.parse::<PeerId>().is_err() {
                return LedgerResponse::Error {
                    message: "invalid target peer id".into(),
                };
            }
            let limit = if limit == 0 {
                100
            } else {
                limit.min(1000) as usize
            };
            LedgerResponse::History {
                entries: engine.account_history(&target, limit),
                peer: target,
            }
        }
        LedgerRequest::RegisterManifests { manifests } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if manifests.len() > 128 {
                return LedgerResponse::Error {
                    message: "too many manifests in one batch".into(),
                };
            }
            let mut registered = 0usize;
            let mut skipped = 0usize;
            for reg in manifests {
                if reg.manifest_id.trim().is_empty()
                    || reg.manifest_id.len() > 128
                    || reg.book_id.trim().is_empty()
                    || reg.book_id.len() > 128
                    || reg.original_size == 0
                    || reg.chunks.is_empty()
                    || reg.chunks.len() > 8192
                {
                    skipped += 1;
                    continue;
                }
                let md5 = reg.md5.trim().to_ascii_lowercase();
                let known_book = engine.rewarded_books.contains(&reg.book_id)
                    || engine.demand.contains_key(&reg.book_id);
                let catalog_ok = match &engine.catalog {
                    Some(catalog) if !catalog.is_empty() => {
                        (!md5.is_empty() && catalog.contains_md5(&md5)) || known_book
                    }
                    _ => true,
                };
                if !catalog_ok {
                    skipped += 1;
                    continue;
                }
                let shard_len = arcanet_core::canonical_shard_size(reg.original_size) as u64;
                let mut chunks = BTreeMap::new();
                let mut all_valid = true;
                for chunk_id in &reg.chunks {
                    if !arcanet_core::is_valid_chunk_id(chunk_id) {
                        all_valid = false;
                        break;
                    }
                    chunks.insert(chunk_id.clone(), shard_len);
                }
                if !all_valid || chunks.is_empty() {
                    skipped += 1;
                    continue;
                }
                let already_registered = engine
                    .storage_registry
                    .manifest(&reg.manifest_id)
                    .is_some_and(|existing| {
                        existing.chunks.len() == chunks.len()
                            && chunks
                                .iter()
                                .all(|(k, v)| existing.chunks.get(k) == Some(v))
                    });
                if already_registered {
                    continue;
                }
                engine.register_manifest(
                    &reg.manifest_id,
                    arcanet_ledger::LegalManifest {
                        chunks,
                        allowed_holders: BTreeMap::new(),
                    },
                );
                registered += 1;
            }
            if registered > 0 {
                if let Err(e) = save(engine) {
                    return LedgerResponse::Error { message: e };
                }
                info!(
                    "[Ledger] 自动登记合法 Manifest {} 个（跳过 {} 个）",
                    registered, skipped
                );
            }
            LedgerResponse::Ok {
                message: format!("manifests registered={registered} skipped={skipped}"),
            }
        }
        LedgerRequest::SubmitInventory { entries } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if entries.len() > 4096 {
                return LedgerResponse::Error {
                    message: "inventory too large".into(),
                };
            }
            let weight =
                arcanet_ledger::verify_storage_weight(&peer_id, &entries, &engine.storage_registry);
            let legal_chunks = whitelisted_chunks_for(&peer_id, &entries, &engine.storage_registry);
            if weight == 0 || legal_chunks.is_empty() {
                return LedgerResponse::Error {
                    message: "no whitelisted chunks in inventory".into(),
                };
            }
            engine.submit_inventory(&peer_id, entries);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % legal_chunks.len();
            let chunk_id = legal_chunks[idx].clone();
            issue_storage_challenge(peer_id, chunk_id, nonce, challenges, merkle_roots)
        }
        LedgerRequest::InventoryBatch {
            sync_id,
            seq,
            data,
            done,
        } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let ack = match engine.submit_inventory_batch(&peer_id, sync_id, seq, &data, done) {
                Ok(ack) => ack,
                Err(e) => {
                    return LedgerResponse::Error { message: e };
                }
            };
            if !done {
                return LedgerResponse::Ok {
                    message: format!("inventory batch accepted: legal_chunks={}", ack.legal_chunks),
                };
            }
            let count = engine.compact_inventory_chunk_count(&peer_id);
            if count == 0 || ack.weight_bytes == 0 {
                info!(
                    "[Ledger] 分片库存同步完成 peer={} legal_chunks=0 weight_bytes=0",
                    short_id(&peer_id)
                );
                return LedgerResponse::Ok {
                    message: "inventory synced: chunks=0 weight=0".into(),
                };
            }
            info!(
                "[Ledger] 分片库存同步完成 peer={} legal_chunks={} weight_bytes={}",
                short_id(&peer_id),
                count,
                ack.weight_bytes
            );
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % count;
            let Some(chunk_bytes) = engine.compact_inventory_chunk_at(&peer_id, idx) else {
                return LedgerResponse::Error {
                    message: "inventory empty after verification".into(),
                };
            };
            let chunk_id = arcanet_ledger::encode_chunk_id_hex(&chunk_bytes);
            issue_storage_challenge(peer_id, chunk_id, nonce, challenges, merkle_roots)
        }
        LedgerRequest::RequestStorageChallenge => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let count = engine.peer_storage_chunk_count(&peer_id);
            if count == 0 {
                return LedgerResponse::Ok {
                    message: "no storage inventory to challenge".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let idx = (nonce as usize) % count;
            let Some(chunk_id) = engine.peer_storage_chunk_id(&peer_id, idx) else {
                return LedgerResponse::Error {
                    message: "inventory chunk lookup failed".into(),
                };
            };
            issue_storage_challenge(peer_id, chunk_id, nonce, challenges, merkle_roots)
        }
        LedgerRequest::SubmitStorageProof {
            challenge_id,
            chunk_id,
            data,
            proof_mode,
            subchunk_merkle,
        } => {
            let Some(pending) = challenges.remove(&challenge_id) else {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} reason=unknown or expired challenge",
                    peer_id
                );
                return LedgerResponse::Error {
                    message: "unknown or expired challenge".into(),
                };
            };
            if pending.peer != peer_id || pending.chunk_id != chunk_id {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} reason=challenge mismatch",
                    peer_id
                );
                return LedgerResponse::Error {
                    message: "challenge mismatch".into(),
                };
            }
            let valid = match proof_mode.as_str() {
                "chunk" => {
                    let ok = data.len() <= 256 * 1024
                        && blake3::hash(&data).to_hex().as_str() == chunk_id;
                    if ok && merkle_roots.len() < MAX_CACHED_MERKLE_ROOTS {
                        merkle_roots
                            .entry(chunk_id.clone())
                            .or_insert_with(|| compute_subchunk_merkle_root(&data));
                    }
                    ok
                }
                "subchunk_merkle" => pending.expected_merkle_root.is_some_and(|root| {
                    verify_subchunk_merkle_proof(&data, &subchunk_merkle, pending.nonce, &root)
                }),
                _ => false,
            };
            let current_hour = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() / 3600)
                .unwrap_or(0);
            if !valid {
                warn!(
                    "[Ledger] 存储挑战失败 peer={} chunk={} proof_mode={} bytes={} reason=invalid proof",
                    peer_id,
                    chunk_id,
                    proof_mode,
                    data.len()
                );
                engine.record_storage_challenge(&peer_id, 0, false);
                let _ = save(engine);
                return LedgerResponse::Error {
                    message: "storage proof failed".into(),
                };
            }
            // `storage_valid_until_hour` is an exclusive hour bound. The +1
            // makes a configured N-hour interval cover at least N full hours
            // instead of expiring at the next top-of-hour boundary.
            let valid_until =
                current_hour + engine.params.storage_challenge_interval_hours + 1;
            engine.record_storage_challenge(&peer_id, valid_until, true);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            let weight = engine.peer_storage_weight(&peer_id);
            info!(
                "[Ledger] 存储挑战通过 peer={} weight_bytes={} valid_until_hour={}",
                peer_id, weight, valid_until
            );
            LedgerResponse::StorageAccepted {
                weight_bytes: weight,
                valid_until_hour: valid_until,
            }
        }
        LedgerRequest::OpenDownload {
            book_size,
            download_id,
            book_id,
            manifest_id,
        } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if download_id.is_empty() || download_id.len() > 64 {
                return LedgerResponse::Error {
                    message: "invalid download_id".into(),
                };
            }
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            match engine.open_download(
                &download_id,
                &peer_id,
                book_size,
                book_id.as_deref(),
                now_unix,
            ) {
                Ok(escrow) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    let ticket_manifest = manifest_id
                        .or_else(|| book_id.clone())
                        .unwrap_or_default();
                    let expires_unix =
                        now_unix.saturating_add(engine.params.download_timeout_secs);
                    LedgerResponse::DownloadOpened {
                        download_id: download_id.clone(),
                        price_units: escrow.price_units,
                        ticket: Some(DownloadTicket {
                            download_id,
                            buyer: peer_id.clone(),
                            manifest_id: ticket_manifest,
                            relay: String::new(),
                            expires_unix,
                            relay_signature: Vec::new(),
                        }),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::SubmitBuyerAck(ack) => {
            if ack.provider_id != peer_id && ack.buyer != peer_id {
                return LedgerResponse::Error {
                    message: "buyer or provider must submit BuyerChunkAck".into(),
                };
            }
            if let Err(message) = verify_buyer_ack_signature(&ack) {
                return LedgerResponse::Error { message };
            }
            match engine.submit_buyer_ack(ack) {
                Ok(()) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: "ack accepted".into(),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::SettleDownload { download_id, acks } => {
            let Some(state) = engine.downloads.get(&download_id) else {
                return LedgerResponse::Error {
                    message: "download not found".into(),
                };
            };
            if state.escrow.buyer != peer_id {
                return LedgerResponse::Error {
                    message: "only buyer can settle this download".into(),
                };
            }
            let book_id = state.escrow.book_id.clone();
            if acks.len() > 4096 {
                return LedgerResponse::Error {
                    message: "too many acks".into(),
                };
            }
            for ack in acks {
                if let Err(message) = verify_buyer_ack_signature(&ack) {
                    return LedgerResponse::Error { message };
                }
                if let Err(e) = engine.submit_buyer_ack(ack) {
                    return LedgerResponse::Error { message: e };
                }
            }
            let slot = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() / 300)
                .unwrap_or(0);
            let eligible = engine.online_eligible(slot);
            let online_peers: Vec<String> = eligible
                .iter()
                .filter(|p| {
                    !engine
                        .accounts
                        .get(*p)
                        .is_some_and(|account| account.is_relay)
                })
                .cloned()
                .collect();
            let online_relays: Vec<String> = eligible
                .iter()
                .filter(|p| {
                    engine
                        .accounts
                        .get(*p)
                        .is_some_and(|account| account.is_relay)
                })
                .cloned()
                .collect();
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            match engine.settle_download(&download_id, &online_peers, &online_relays, seed) {
                Ok(outcome) => {
                    if let Some(book_id) = book_id {
                        let unix = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1);
                        let batch_id = format!(
                            "unlock-{}",
                            &blake3::hash(format!("{peer_id}|{book_id}|{unix}").as_bytes())
                                .to_hex()
                                .to_string()[..24]
                        );
                        let start_online = engine
                            .demand
                            .get(&book_id)
                            .map(|tracker| engine.online_minutes_total(&tracker.importer))
                            .unwrap_or(0);
                        let associated = engine.demand.get(&book_id).is_some_and(|tracker| {
                            engine.are_transfer_linked(&peer_id, &tracker.importer)
                        });
                        if let Err(e) = engine.record_demand_download(
                            &book_id,
                            &peer_id,
                            associated,
                            &batch_id,
                            start_online,
                        ) {
                            warn!("[Ledger] 记录需求下载失败 book={book_id}: {e}");
                        }
                    }
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Settlement(outcome)
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::TimeoutDownload { download_id } => {
            match engine.timeout_download(&download_id) {
                Ok(outcome) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Settlement(outcome)
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::Transfer { to, amount_units } => {
            let Ok(recipient) = to.parse::<PeerId>() else {
                return LedgerResponse::Error {
                    message: "invalid recipient peer id".into(),
                };
            };
            let to_id = recipient.to_string();
            match engine.transfer(&peer_id, &to_id, amount_units, slot) {
                Ok(receipt) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Transferred {
                        from: receipt.from,
                        to: receipt.to,
                        amount_units: receipt.amount_units,
                        net_units: receipt.net_units,
                        tax_burned_units: receipt.tax_burned_units,
                        balance_units: engine.ledger.balance(&peer_id),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::ResetTestnet => {
            let is_relay = engine
                .accounts
                .get(&peer_id)
                .is_some_and(|account| account.is_relay);
            if !is_relay {
                return LedgerResponse::Error {
                    message: "only relay may reset the testnet ledger".into(),
                };
            }
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            match engine.reset(seed) {
                Ok(mut fresh) => {
                    fresh.register_account(&peer_id, true, slot);
                    let genesis = fresh.genesis_hash.clone();
                    *engine = fresh;
                    challenges.clear();
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::Ok {
                        message: format!("testnet ledger reset; genesis={genesis}"),
                    }
                }
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::ClaimCatalogImport { books } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if books.len() > 20_000 {
                return LedgerResponse::Error {
                    message: "import batch too large".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let batch_id = format!(
                "import-{}",
                &blake3::hash(format!("{peer_id}|{}|{nonce}", books.len()).as_bytes())
                    .to_hex()
                    .to_string()[..24]
            );
            let start_online = engine.online_minutes_total(&peer_id);
            match engine.claim_catalog_import(&batch_id, &peer_id, &books, start_online) {
                Ok(Some(grant)) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::ImportGrant {
                        granted: true,
                        batch_id: Some(batch_id),
                        book_count: grant.batch.book_count,
                        immediate_units: grant.immediate_units,
                        remaining_units: grant.batch.remaining_units,
                    }
                }
                Ok(None) => LedgerResponse::ImportGrant {
                    granted: false,
                    batch_id: None,
                    book_count: 0,
                    immediate_units: 0,
                    remaining_units: 0,
                },
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::RegisterNonCatalogBook { book_id } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            engine.register_non_catalog_candidate(&book_id, &peer_id);
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: "candidate registered".into(),
            }
        }
        LedgerRequest::RegisterNonCatalogBooks { book_ids } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            if book_ids.len() > 20_000 {
                return LedgerResponse::Error {
                    message: "candidate batch too large".into(),
                };
            }
            for book_id in &book_ids {
                engine.register_non_catalog_candidate(book_id, &peer_id);
            }
            if let Err(e) = save(engine) {
                return LedgerResponse::Error { message: e };
            }
            LedgerResponse::Ok {
                message: format!("candidates registered: {}", book_ids.len()),
            }
        }
        LedgerRequest::DemandDownload { book_id } => {
            if !engine.accounts.contains_key(&peer_id) {
                return LedgerResponse::Error {
                    message: "register first".into(),
                };
            }
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            let batch_id = format!(
                "unlock-{}",
                &blake3::hash(format!("{peer_id}|{book_id}|{nonce}").as_bytes())
                    .to_hex()
                    .to_string()[..24]
            );
            let start_online = engine
                .demand
                .get(&book_id)
                .map(|tracker| engine.online_minutes_total(&tracker.importer))
                .unwrap_or(0);
            let associated = engine
                .demand
                .get(&book_id)
                .is_some_and(|tracker| engine.are_transfer_linked(&peer_id, &tracker.importer));
            match engine.record_demand_download(
                &book_id,
                &peer_id,
                associated,
                &batch_id,
                start_online,
            ) {
                Ok(Some(grant)) => {
                    if let Err(e) = save(engine) {
                        return LedgerResponse::Error { message: e };
                    }
                    LedgerResponse::ImportGrant {
                        granted: true,
                        batch_id: Some(batch_id),
                        book_count: grant.batch.book_count,
                        immediate_units: grant.immediate_units,
                        remaining_units: grant.batch.remaining_units,
                    }
                }
                Ok(None) => LedgerResponse::ImportGrant {
                    granted: false,
                    batch_id: None,
                    book_count: 0,
                    immediate_units: 0,
                    remaining_units: 0,
                },
                Err(e) => LedgerResponse::Error { message: e },
            }
        }
        LedgerRequest::QueryDetails { peer } => {
            let target = match peer
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(raw) => match raw.parse::<PeerId>() {
                    Ok(parsed) => parsed.to_string(),
                    Err(_) => {
                        return LedgerResponse::Error {
                            message: "invalid peer id".into(),
                        };
                    }
                },
                None => peer_id.clone(),
            };
            let current_hour = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() / 3600)
                .unwrap_or(0);
            let mut storage_weight_bytes = engine.peer_storage_weight(&target);
            let storage_chunk_count = {
                let compact = engine.compact_inventory_chunk_count(&target);
                if compact > 0 {
                    compact
                } else {
                    engine
                        .inventories
                        .get(&target)
                        .map(|entries| {
                            whitelisted_chunks_for(&target, entries, &engine.storage_registry).len()
                        })
                        .unwrap_or(0)
                }
            };
            if storage_chunk_count == 0 {
                storage_weight_bytes = 0;
            }
            let storage_valid_until_hour = engine.storage_valid_until_hour.get(&target).copied();
            let mut import_batches: Vec<ledger_protocol::ImportBatchSummary> = engine
                .import_batches
                .values()
                .filter(|batch| batch.importer == target)
                .map(|batch| ledger_protocol::ImportBatchSummary {
                    batch_id: batch.batch_id.clone(),
                    book_count: batch.book_count,
                    catalog_track: batch.catalog_track,
                    paid_units: batch.paid_units,
                    remaining_units: batch.remaining_units,
                    burned_units: batch.burned_units,
                    periods_paid: batch.periods_paid,
                    completed: batch.completed,
                    audit_state: format!("{:?}", batch.audit_state),
                })
                .collect();
            import_batches.sort_by(|a, b| a.batch_id.cmp(&b.batch_id));
            let active_vesting_batches = import_batches.iter().filter(|b| !b.completed).count();
            let vesting_remaining_units = import_batches.iter().map(|b| b.remaining_units).sum();
            let vesting_paid_units = import_batches.iter().map(|b| b.paid_units).sum();
            let pending_demand_books = engine
                .demand
                .iter()
                .filter(|(book_id, tracker)| {
                    tracker.importer == target && !engine.rewarded_books.contains(*book_id)
                })
                .count();
            LedgerResponse::Details {
                peer: target.clone(),
                registered: engine.accounts.contains_key(&target),
                balance_units: engine.ledger.balance(&target),
                download_price_units: engine.params.download_price_units,
                storage_weight_bytes,
                storage_chunk_count,
                storage_valid_until_hour,
                current_hour,
                active_vesting_batches,
                vesting_remaining_units,
                vesting_paid_units,
                import_batches,
                pending_demand_books,
            }
        }
        LedgerRequest::SyncSnapshot { after_seq } => {
            let seq = engine.event_count();
            if seq == after_seq && after_seq > 0 {
                return LedgerResponse::Ok {
                    message: "snapshot up to date".into(),
                };
            }
            let state_json = match serde_json::to_vec(engine) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return LedgerResponse::Error {
                        message: format!("serialize ledger snapshot failed: {e}"),
                    };
                }
            };
            LedgerResponse::Snapshot {
                primary_relay: String::new(),
                network_id: engine.network_id.clone(),
                genesis_hash: engine.genesis_hash.clone(),
                seq,
                checkpoint_hash: engine.checkpoint_hash(),
                state_json,
                relay_signature: Vec::new(),
            }
        }
    }
}


#[cfg(test)]
mod ledger_handler_tests {
    use super::*;

    #[test]
    fn relay_ledger_register_faucet_heartbeat_and_persist() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-p2p-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 5).unwrap();
        let mut challenges = HashMap::new();

        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Heartbeat,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::QueryAccount,
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Account {
                registered,
                balance_units,
                online_minutes,
                faucet_claimed,
                ..
            } => {
                assert!(registered);
                assert_eq!(balance_units, arcanet_ledger::UNITS_PER_ARC);
                assert!(online_minutes > 0);
                assert!(faucet_claimed);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        let loaded = arcanet_ledger::LedgerEngine::load(&path).unwrap().unwrap();
        assert_eq!(
            loaded.ledger.balance(&peer.to_string()),
            arcanet_ledger::UNITS_PER_ARC
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_inventory_batches_report_full_weight_and_challenge() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!(
            "arcanet-ledger-stream-inventory-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 9).unwrap();
        let mut challenges = HashMap::new();
        let proof_data = b"streamed inventory chunk payload".to_vec();
        let chunk_id = blake3::hash(&proof_data).to_hex().to_string();
        let chunk_bytes = arcanet_ledger::decode_chunk_id_bytes(&chunk_id).unwrap();
        let mut manifest = arcanet_ledger::LegalManifest::default();
        manifest.chunks.insert(chunk_id.clone(), 262_144);
        // Register after the account so the relay accepts inventory batches.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        engine.register_manifest("manifest-stream", manifest);

        let mut payload = Vec::new();
        payload.extend_from_slice(&chunk_bytes);
        payload.extend_from_slice(&[0xAB; 32]); // non-whitelisted chunk
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::InventoryBatch {
                sync_id: 7,
                seq: 0,
                data: payload.clone(),
                done: false,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        // Duplicate the same chunk in the final batch: weight must not double.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::InventoryBatch {
                sync_id: 7,
                seq: 1,
                data: payload,
                done: true,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data: proof_data.clone(),
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, 262_144);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let peer_id = peer.to_string();
        assert_eq!(engine.compact_inventory_chunk_count(&peer_id), 1);

        // Refresh requests reuse the cached inventory and issue a fresh
        // one-chunk challenge without another inventory upload.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::RequestStorageChallenge,
            &mut engine,
            &mut challenges,
            &path,
        );
        let (refresh_challenge, refresh_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected refresh response: {other:?}"),
        };
        assert_eq!(refresh_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id: refresh_challenge,
                chunk_id: refresh_chunk,
                data: proof_data,
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::StorageAccepted { .. }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_inventory_challenge_and_proof_roundtrip() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let peer_id = peer.to_string();
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-storage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 6).unwrap();
        let data = b"verified chunk payload".to_vec();
        let chunk_id = blake3::hash(&data).to_hex().to_string();
        let mut manifest = arcanet_ledger::LegalManifest::default();
        manifest.chunks.insert(chunk_id.clone(), data.len() as u64);
        manifest
            .allowed_holders
            .insert(chunk_id.clone(), vec![peer_id.clone()]);
        engine.register_manifest("manifest-1", manifest);
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![arcanet_ledger::InventoryEntry {
                    manifest_id: "manifest-1".into(),
                    chunk_id: chunk_id.clone(),
                    bytes: data.len() as u64,
                }],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected challenge: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data: data.clone(),
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, data.len() as u64);
            }
            other => panic!("unexpected proof response: {other:?}"),
        }
        assert!(engine.storage_valid_until_hour.contains_key(&peer_id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_escrow_ack_and_settlement_roundtrip() {
        let buyer_key = Keypair::generate_ed25519();
        let buyer = PeerId::from(buyer_key.public());
        let provider = PeerId::from(Keypair::generate_ed25519().public());
        let peer1 = PeerId::from(Keypair::generate_ed25519().public());
        let relay1 = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-dl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 8).unwrap();
        let mut challenges = HashMap::new();
        // Relays are operator-registered roles; clients cannot self-claim relay status.
        engine.register_account(&relay1.to_string(), true, 0);
        for peer in [&buyer, &provider, &peer1, &relay1] {
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Heartbeat,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            buyer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let download_id = match handle_ledger_request(
            buyer,
            LedgerRequest::OpenDownload {
                book_size: 1000,
                download_id: "dl-test".into(),
                book_id: None,
                manifest_id: None,
            },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::DownloadOpened {
                download_id,
                price_units,
                ..
            } => {
                assert_eq!(price_units, arcanet_ledger::UNITS_PER_ARC);
                download_id
            }
            other => panic!("unexpected open response: {other:?}"),
        };
        let buyer_id = buyer.to_string();
        let provider_id = provider.to_string();
        let signature = buyer_key
            .sign(&ledger_protocol::buyer_ack_payload(
                &download_id,
                &buyer_id,
                "c1",
                &provider_id,
                500,
            ))
            .unwrap();
        let ack = arcanet_ledger::BuyerChunkAck {
            download_id: download_id.clone(),
            buyer: buyer_id,
            chunk_id: "c1".into(),
            provider_id,
            bytes: 500,
            buyer_signature: signature,
        };
        let resp = handle_ledger_request(
            provider,
            LedgerRequest::SubmitBuyerAck(ack.clone()),
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            buyer,
            LedgerRequest::SettleDownload {
                download_id,
                acks: vec![ack],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Settlement(outcome) => {
                assert_eq!(
                    outcome.provider_payouts.get(&provider.to_string()),
                    Some(&50_000_000)
                );
                assert_eq!(outcome.burned_units, 30_000_000);
            }
            other => panic!("unexpected settlement: {other:?}"),
        }
        // A provider may additionally win the 15% random online-peer share.
        assert!(engine.ledger.balance(&provider.to_string()) >= 50_000_000);
        assert!(engine.ledger.is_conserved());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paid_download_with_book_id_unlocks_non_catalog_demand_reward() {
        let importer = PeerId::from(Keypair::generate_ed25519().public());
        let buyer_a_key = Keypair::generate_ed25519();
        let buyer_b_key = Keypair::generate_ed25519();
        let buyer_a = PeerId::from(buyer_a_key.public());
        let buyer_b = PeerId::from(buyer_b_key.public());
        let provider = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-demand-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 12).unwrap();
        let mut challenges = HashMap::new();
        for peer in [importer, buyer_a, buyer_b, provider] {
            let _ = handle_ledger_request(
                peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            importer,
            LedgerRequest::RegisterNonCatalogBook {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        for (idx, (buyer, buyer_key)) in [(buyer_a, &buyer_a_key), (buyer_b, &buyer_b_key)]
            .into_iter()
            .enumerate()
        {
            let _ = handle_ledger_request(
                buyer,
                LedgerRequest::Faucet,
                &mut engine,
                &mut challenges,
                &path,
            );
            let download_id = format!("dl-demand-{idx}");
            let resp = handle_ledger_request(
                buyer,
                LedgerRequest::OpenDownload {
                    book_size: 1000,
                    download_id: download_id.clone(),
                    book_id: Some("new-book".into()),
                    manifest_id: None,
                },
                &mut engine,
                &mut challenges,
                &path,
            );
            assert!(matches!(resp, LedgerResponse::DownloadOpened { .. }));
            let buyer_id = buyer.to_string();
            let provider_id = provider.to_string();
            let signature = buyer_key
                .sign(&ledger_protocol::buyer_ack_payload(
                    &download_id,
                    &buyer_id,
                    "c1",
                    &provider_id,
                    100,
                ))
                .unwrap();
            let ack = arcanet_ledger::BuyerChunkAck {
                download_id: download_id.clone(),
                buyer: buyer_id,
                chunk_id: "c1".into(),
                provider_id,
                bytes: 100,
                buyer_signature: signature,
            };
            let resp = handle_ledger_request(
                buyer,
                LedgerRequest::SettleDownload {
                    download_id,
                    acks: vec![ack],
                },
                &mut engine,
                &mut challenges,
                &path,
            );
            assert!(matches!(resp, LedgerResponse::Settlement(_)));
        }
        assert!(engine.rewarded_books.contains("new-book"));
        assert_eq!(
            engine.ledger.balance(&importer.to_string()),
            arcanet_ledger::ArcParams::testnet().import_immediate_units
        );
        assert!(engine.ledger.is_conserved());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_registered_manifest_counts_storage_without_holder_list() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let peer_id = peer.to_string();
        let dir = std::env::temp_dir().join(format!(
            "arcanet-ledger-automanifest-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 41).unwrap();
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let shard_len = arcanet_core::canonical_shard_size(10_000) as u64;
        let data = vec![7u8; shard_len as usize];
        let chunk_id = blake3::hash(&data).to_hex().to_string();
        let entry = arcanet_ledger::InventoryEntry {
            manifest_id: "manifest-auto".into(),
            chunk_id: chunk_id.clone(),
            bytes: shard_len,
        };
        // Before registration the chunk has zero weight and is rejected.
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![entry.clone()],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));

        let resp = handle_ledger_request(
            peer,
            LedgerRequest::RegisterManifests {
                manifests: vec![ledger_protocol::ManifestRegistration {
                    manifest_id: "manifest-auto".into(),
                    book_id: "b".repeat(64),
                    md5: String::new(),
                    original_size: 10_000,
                    chunks: vec![chunk_id.clone()],
                }],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![entry],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let (challenge_id, challenged_chunk) = match resp {
            LedgerResponse::StorageChallenge {
                challenge_id,
                chunk_id,
                ..
            } => (challenge_id, chunk_id),
            other => panic!("unexpected challenge: {other:?}"),
        };
        assert_eq!(challenged_chunk, chunk_id);
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SubmitStorageProof {
                challenge_id,
                chunk_id: chunk_id.clone(),
                data,
                proof_mode: "chunk".into(),
                subchunk_merkle: Vec::new(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::StorageAccepted { weight_bytes, .. } => {
                assert_eq!(weight_bytes, shard_len);
            }
            other => panic!("unexpected proof response: {other:?}"),
        }
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::QueryHistory {
                peer: None,
                limit: 10,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::History {
                peer: target,
                entries,
            } => {
                assert_eq!(target, peer_id);
                assert!(entries.iter().any(|entry| entry.kind == "faucet"));
            }
            other => panic!("unexpected history response: {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_ledger_applies_new_runtime_params_without_resetting_state() {
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 30).unwrap();
        let network = engine.network_id.clone();
        let genesis = engine.genesis_hash.clone();
        engine.register_account("alice", false, 0);
        let mut params = arcanet_ledger::ArcParams::testnet();
        params.network_id = "should-not-replace".into();
        params.online_interval_min_secs = 60;
        params.online_interval_max_secs = 60;
        apply_runtime_ledger_params(&mut engine, params);
        assert_eq!(engine.params.online_interval_min_secs, 60);
        assert_eq!(engine.params.online_interval_max_secs, 60);
        assert_eq!(engine.network_id, network);
        assert_eq!(engine.params.network_id, network);
        assert_eq!(engine.genesis_hash, genesis);
        assert!(engine.accounts.contains_key("alice"));
    }

    #[test]
    fn transfer_protocol_burns_tax_and_persists_link() {
        let sender = PeerId::from(Keypair::generate_ed25519().public());
        let recipient = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-transfer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 15).unwrap();
        let mut challenges = HashMap::new();
        for peer in [sender, recipient] {
            let _ = handle_ledger_request(
                peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            sender,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let resp = handle_ledger_request(
            sender,
            LedgerRequest::Transfer {
                to: recipient.to_string(),
                amount_units: 100_000_000,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::Transferred {
                net_units,
                tax_burned_units,
                balance_units,
                ..
            } => {
                assert_eq!(net_units, 90_000_000);
                assert_eq!(tax_burned_units, 10_000_000);
                assert_eq!(balance_units, 0);
            }
            other => panic!("unexpected transfer response: {other:?}"),
        }
        assert_eq!(engine.ledger.balance(&recipient.to_string()), 90_000_000);
        assert!(engine.are_transfer_linked(&sender.to_string(), &recipient.to_string()));
        assert!(engine.ledger.is_conserved());
        let loaded = arcanet_ledger::LedgerEngine::load(&path).unwrap().unwrap();
        assert!(loaded.are_transfer_linked(&sender.to_string(), &recipient.to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relay_checkpoint_signature_verifies_and_detects_tampering() {
        let relay_key = Keypair::generate_ed25519();
        let relay = PeerId::from(relay_key.public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-checkpoint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 14).unwrap();
        let mut challenges = HashMap::new();
        let response = handle_ledger_request(
            relay,
            LedgerRequest::QueryCheckpoint,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(!verify_checkpoint_signature(&response));
        let signed = sign_checkpoint_response(response, &relay_key, &relay);
        assert!(verify_checkpoint_signature(&signed));
        let tampered = match signed {
            LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq,
                hash,
                relay,
                relay_signature,
            } => LedgerResponse::Checkpoint {
                network_id,
                genesis_hash,
                seq: seq + 1,
                hash,
                relay,
                relay_signature,
            },
            other => panic!("unexpected: {other:?}"),
        };
        assert!(!verify_checkpoint_signature(&tampered));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_rejects_invalid_ack_and_reset_is_relay_only() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let relay = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-security-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 13).unwrap();
        let mut challenges = HashMap::new();
        engine.register_account(&relay.to_string(), true, 0);
        for p in [peer, relay] {
            let _ = handle_ledger_request(
                p,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::OpenDownload {
                book_size: 1000,
                download_id: "dl-sec".into(),
                book_id: None,
                manifest_id: None,
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let forged = arcanet_ledger::BuyerChunkAck {
            download_id: "dl-sec".into(),
            buyer: peer.to_string(),
            chunk_id: "c1".into(),
            provider_id: relay.to_string(),
            bytes: 100,
            buyer_signature: vec![0; 64],
        };
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::SettleDownload {
                download_id: "dl-sec".into(),
                acks: vec![forged],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        assert!(engine.downloads.contains_key("dl-sec"));

        let old_genesis = engine.genesis_hash.clone();
        let resp = handle_ledger_request(
            peer,
            LedgerRequest::ResetTestnet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Error { .. }));
        assert_eq!(engine.genesis_hash, old_genesis);
        let resp = handle_ledger_request(
            relay,
            LedgerRequest::ResetTestnet,
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        assert_ne!(engine.genesis_hash, old_genesis);
        assert!(engine.downloads.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_catalog_and_demand_protocol_roundtrip() {
        let alice = PeerId::from(Keypair::generate_ed25519().public());
        let bob = PeerId::from(Keypair::generate_ed25519().public());
        let carol = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!("arcanet-ledger-imp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 9).unwrap();
        let md5 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        engine.set_catalog(arcanet_ledger::CatalogSnapshot::from_md5s(1, [md5]));
        let mut challenges = HashMap::new();
        for peer in [&alice, &bob, &carol] {
            let _ = handle_ledger_request(
                *peer,
                LedgerRequest::Register,
                &mut engine,
                &mut challenges,
                &path,
            );
        }
        let resp = handle_ledger_request(
            alice,
            LedgerRequest::ClaimCatalogImport {
                books: vec![("book-1".into(), md5.into())],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match resp {
            LedgerResponse::ImportGrant {
                granted,
                book_count,
                immediate_units,
                ..
            } => {
                assert!(granted);
                assert_eq!(book_count, 1);
                assert_eq!(immediate_units, 200_000);
            }
            other => panic!("unexpected grant: {other:?}"),
        }
        let resp = handle_ledger_request(
            alice,
            LedgerRequest::RegisterNonCatalogBook {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(resp, LedgerResponse::Ok { .. }));
        let resp = handle_ledger_request(
            bob,
            LedgerRequest::DemandDownload {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            resp,
            LedgerResponse::ImportGrant { granted: false, .. }
        ));
        let resp = handle_ledger_request(
            carol,
            LedgerRequest::DemandDownload {
                book_id: "new-book".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            resp,
            LedgerResponse::ImportGrant { granted: true, .. }
        ));
        assert_eq!(
            engine.ledger.balance(&alice.to_string()),
            400_000,
            "catalog immediate + unlocked immediate"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_details_reports_storage_vesting_and_demand() {
        let alice = PeerId::from(Keypair::generate_ed25519().public());
        let holder = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-details-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 17).unwrap();
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            alice,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        engine.set_catalog(arcanet_ledger::CatalogSnapshot::from_md5s(
            1,
            ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()],
        ));
        let _ = handle_ledger_request(
            alice,
            LedgerRequest::ClaimCatalogImport {
                books: vec![(
                    "book-cat".into(),
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                )],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let _ = handle_ledger_request(
            alice,
            LedgerRequest::RegisterNonCatalogBook {
                book_id: "book-pending".into(),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let chunk_id = "1".repeat(64);
        let mut chunks = BTreeMap::new();
        chunks.insert(chunk_id.clone(), 4096);
        engine.register_manifest(
            "m-details",
            arcanet_ledger::LegalManifest {
                chunks,
                allowed_holders: BTreeMap::new(),
            },
        );
        let _ = handle_ledger_request(
            holder,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let _ = handle_ledger_request(
            holder,
            LedgerRequest::SubmitInventory {
                entries: vec![arcanet_ledger::InventoryEntry {
                    manifest_id: "m-details".into(),
                    chunk_id: chunk_id.clone(),
                    bytes: 4096,
                }],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        match handle_ledger_request(
            alice,
            LedgerRequest::QueryDetails { peer: None },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::Details {
                registered,
                download_price_units,
                active_vesting_batches,
                vesting_paid_units,
                vesting_remaining_units,
                pending_demand_books,
                ..
            } => {
                assert!(registered);
                assert_eq!(
                    download_price_units,
                    arcanet_ledger::ArcParams::testnet().download_price_units
                );
                assert_eq!(active_vesting_batches, 1);
                assert_eq!(vesting_paid_units, 200_000);
                assert_eq!(vesting_remaining_units, 9_800_000);
                assert_eq!(pending_demand_books, 1);
            }
            other => panic!("unexpected response: {other:?}"),
        }
        match handle_ledger_request(
            alice,
            LedgerRequest::QueryDetails {
                peer: Some(holder.to_string()),
            },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::Details {
                storage_weight_bytes,
                storage_chunk_count,
                ..
            } => {
                assert_eq!(storage_weight_bytes, 4096);
                assert_eq!(storage_chunk_count, 1);
            }
            other => panic!("unexpected holder response: {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn subchunk_merkle_proof_roundtrip_and_tamper_rejection() {
        let peer_kp = Keypair::generate_ed25519();
        let peer = PeerId::from(peer_kp.public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-merkle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 21).unwrap();
        let mut challenges = HashMap::new();
        let mut merkle_roots = HashMap::new();
        let _ = handle_ledger_request_with_merkle(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &mut merkle_roots,
            &path,
        );
        let chunk_data = vec![0x5au8; 10_000];
        let chunk_id = blake3::hash(&chunk_data).to_hex().to_string();
        let mut chunks = BTreeMap::new();
        chunks.insert(chunk_id.clone(), chunk_data.len() as u64);
        engine.register_manifest(
            "m-merkle",
            arcanet_ledger::LegalManifest {
                chunks,
                allowed_holders: BTreeMap::new(),
            },
        );
        // 1st challenge uses "chunk" mode and caches the 4 KiB Merkle root.
        let (cid1, mode1) = match handle_ledger_request_with_merkle(
            peer,
            LedgerRequest::SubmitInventory {
                entries: vec![arcanet_ledger::InventoryEntry {
                    manifest_id: "m-merkle".into(),
                    chunk_id: chunk_id.clone(),
                    bytes: chunk_data.len() as u64,
                }],
            },
            &mut engine,
            &mut challenges,
            &mut merkle_roots,
            &path,
        ) {
            LedgerResponse::StorageChallenge {
                challenge_id,
                proof_mode,
                ..
            } => (challenge_id, proof_mode),
            other => panic!("unexpected challenge: {other:?}"),
        };
        assert_eq!(mode1, "chunk");
        assert!(matches!(
            handle_ledger_request_with_merkle(
                peer,
                LedgerRequest::SubmitStorageProof {
                    challenge_id: cid1,
                    chunk_id: chunk_id.clone(),
                    data: chunk_data.clone(),
                    proof_mode: "chunk".into(),
                    subchunk_merkle: Vec::new(),
                },
                &mut engine,
                &mut challenges,
                &mut merkle_roots,
                &path,
            ),
            LedgerResponse::StorageAccepted { .. }
        ));
        assert!(merkle_roots.contains_key(&chunk_id));

        // 2nd challenge uses "subchunk_merkle" mode (4 KiB slice + proof).
        let (cid2, nonce2, mode2) = match handle_ledger_request_with_merkle(
            peer,
            LedgerRequest::RequestStorageChallenge,
            &mut engine,
            &mut challenges,
            &mut merkle_roots,
            &path,
        ) {
            LedgerResponse::StorageChallenge {
                challenge_id,
                nonce,
                proof_mode,
                ..
            } => (challenge_id, nonce, proof_mode),
            other => panic!("unexpected renewal challenge: {other:?}"),
        };
        assert_eq!(mode2, "subchunk_merkle");
        let (leaf_data, proof_bytes) = build_subchunk_merkle_proof(&chunk_data, nonce2);
        assert!(leaf_data.len() <= SUBCHUNK_SIZE);
        assert!(proof_bytes.len() < 512);
        assert!(matches!(
            handle_ledger_request_with_merkle(
                peer,
                LedgerRequest::SubmitStorageProof {
                    challenge_id: cid2,
                    chunk_id: chunk_id.clone(),
                    data: leaf_data.clone(),
                    proof_mode: "subchunk_merkle".into(),
                    subchunk_merkle: proof_bytes.clone(),
                },
                &mut engine,
                &mut challenges,
                &mut merkle_roots,
                &path,
            ),
            LedgerResponse::StorageAccepted { .. }
        ));

        // Tampered subchunk data must fail.
        let (cid3, nonce3, _) = match handle_ledger_request_with_merkle(
            peer,
            LedgerRequest::RequestStorageChallenge,
            &mut engine,
            &mut challenges,
            &mut merkle_roots,
            &path,
        ) {
            LedgerResponse::StorageChallenge {
                challenge_id,
                nonce,
                proof_mode,
                ..
            } => (challenge_id, nonce, proof_mode),
            other => panic!("unexpected 3rd challenge: {other:?}"),
        };
        let (mut bad_leaf, bad_proof) = build_subchunk_merkle_proof(&chunk_data, nonce3);
        bad_leaf[0] ^= 0xff;
        assert!(matches!(
            handle_ledger_request_with_merkle(
                peer,
                LedgerRequest::SubmitStorageProof {
                    challenge_id: cid3,
                    chunk_id,
                    data: bad_leaf,
                    proof_mode: "subchunk_merkle".into(),
                    subchunk_merkle: bad_proof,
                },
                &mut engine,
                &mut challenges,
                &mut merkle_roots,
                &path,
            ),
            LedgerResponse::Error { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_ticket_voucher_verifies_and_rejects_forgery() {
        let relay_kp = Keypair::generate_ed25519();
        let relay_peer = PeerId::from(relay_kp.public());
        let buyer_kp = Keypair::generate_ed25519();
        let buyer_peer = PeerId::from(buyer_kp.public());
        let thief_peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-ticket-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 29).unwrap();
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            buyer_peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );
        let _ = handle_ledger_request(
            buyer_peer,
            LedgerRequest::Faucet,
            &mut engine,
            &mut challenges,
            &path,
        );
        let opened = handle_ledger_request(
            buyer_peer,
            LedgerRequest::OpenDownload {
                book_size: 2048,
                download_id: "dl-ticket".into(),
                book_id: Some("b-ticket".into()),
                manifest_id: Some("m-ticket".into()),
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        let signed = sign_relay_ledger_response(opened, &relay_kp, &relay_peer);
        let ticket = match signed {
            LedgerResponse::DownloadOpened {
                ticket: Some(ticket),
                ..
            } => ticket,
            other => panic!("expected signed DownloadTicket, got {other:?}"),
        };
        assert_eq!(ticket.manifest_id, "m-ticket");
        let voucher = cbor4ii::serde::to_vec(Vec::new(), &ticket).unwrap();
        let mut trusted = HashSet::new();
        trusted.insert(relay_peer);

        let now = ticket.expires_unix.saturating_sub(10);
        assert!(verify_download_voucher(&voucher, &buyer_peer, &trusted, now).is_ok());
        assert!(verify_download_voucher(&voucher, &thief_peer, &trusted, now).is_err());
        assert!(
            verify_download_voucher(&voucher, &buyer_peer, &trusted, ticket.expires_unix + 120)
                .is_err()
        );
        assert!(verify_download_voucher(&[], &buyer_peer, &trusted, now).is_err());

        let mut untrusted = HashSet::new();
        untrusted.insert(thief_peer);
        assert!(verify_download_voucher(&voucher, &buyer_peer, &untrusted, now).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn primary_mirror_snapshot_sync_verifies_signature_and_blocks_mirror_writes() {
        let primary_kp = Keypair::generate_ed25519();
        let primary_peer = PeerId::from(primary_kp.public());
        let alice = PeerId::from(Keypair::generate_ed25519().public());
        let dir =
            std::env::temp_dir().join(format!("arcanet-ledger-mirror-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let primary_path = dir.join("primary/state.json");
        let mirror_path = dir.join("mirror/state.json");

        let mut primary =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 33).unwrap();
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            alice,
            LedgerRequest::Register,
            &mut primary,
            &mut challenges,
            &primary_path,
        );
        let _ = handle_ledger_request(
            alice,
            LedgerRequest::Faucet,
            &mut primary,
            &mut challenges,
            &primary_path,
        );

        let raw = handle_ledger_request(
            primary_peer,
            LedgerRequest::SyncSnapshot { after_seq: 0 },
            &mut primary,
            &mut challenges,
            &primary_path,
        );
        let signed = sign_relay_ledger_response(raw, &primary_kp, &primary_peer);
        let synced = verify_and_apply_snapshot(&signed, &primary_peer, &mirror_path)
            .unwrap()
            .expect("snapshot applied");
        assert_eq!(synced.checkpoint_hash(), primary.checkpoint_hash());
        assert_eq!(
            synced.ledger.balance(&alice.to_string()),
            primary.ledger.balance(&alice.to_string())
        );

        // Same sequence returns up-to-date Ok(None).
        let up_to_date = handle_ledger_request(
            primary_peer,
            LedgerRequest::SyncSnapshot {
                after_seq: primary.event_count(),
            },
            &mut primary,
            &mut challenges,
            &primary_path,
        );
        assert!(matches!(
            verify_and_apply_snapshot(&up_to_date, &primary_peer, &mirror_path),
            Ok(None)
        ));

        // Tampered snapshot fails verification.
        if let LedgerResponse::Snapshot {
            primary_relay,
            network_id,
            genesis_hash,
            seq,
            checkpoint_hash,
            mut state_json,
            relay_signature,
        } = signed
        {
            state_json[0] ^= 0xff;
            let tampered = LedgerResponse::Snapshot {
                primary_relay,
                network_id,
                genesis_hash,
                seq,
                checkpoint_hash,
                state_json,
                relay_signature,
            };
            assert!(verify_and_apply_snapshot(&tampered, &primary_peer, &mirror_path).is_err());
        }

        // Mirror read-only guard allows queries and blocks mutations.
        assert!(!is_readonly_mirror_blocked(&LedgerRequest::QueryAccount));
        assert!(!is_readonly_mirror_blocked(&LedgerRequest::QueryDetails {
            peer: None
        }));
        assert!(is_readonly_mirror_blocked(&LedgerRequest::Faucet));
        assert!(is_readonly_mirror_blocked(&LedgerRequest::OpenDownload {
            book_size: 100,
            download_id: "dl".into(),
            book_id: None,
            manifest_id: None,
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_import_claims_merges_md5_and_drops_empty_ids() {
        let deduped = dedup_import_claims([
            ("".into(), "abcd".into()),
            ("book-1".into(), "".into()),
            ("book-2".into(), "ABCDEF1234".into()),
            (" book-1 ".into(), " 0123ABCD ".into()),
        ]);
        assert_eq!(
            deduped,
            vec![
                ("book-1".to_string(), "0123abcd".to_string()),
                ("book-2".to_string(), "abcdef1234".to_string()),
            ]
        );
    }

    #[test]
    fn single_book_claim_and_non_catalog_fallback_update_query_details() {
        let peer = PeerId::from(Keypair::generate_ed25519().public());
        let dir = std::env::temp_dir().join(format!(
            "arcanet-ledger-single-import-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ledger/state.json");
        let mut engine =
            arcanet_ledger::LedgerEngine::new(arcanet_ledger::ArcParams::testnet(), 61).unwrap();
        engine.catalog = Some(arcanet_ledger::CatalogSnapshot::from_md5s(
            1,
            ["11111111111111111111111111111111"],
        ));
        let mut challenges = HashMap::new();
        let _ = handle_ledger_request(
            peer,
            LedgerRequest::Register,
            &mut engine,
            &mut challenges,
            &path,
        );

        // Non-catalog single book: catalog claim returns granted=false,
        // candidate registration puts it into pending_demand_books=1.
        let non_cat = handle_ledger_request(
            peer,
            LedgerRequest::ClaimCatalogImport {
                books: vec![(
                    "noncat-book-1".into(),
                    "22222222222222222222222222222222".into(),
                )],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            non_cat,
            LedgerResponse::ImportGrant { granted: false, .. }
        ));
        let reg = handle_ledger_request(
            peer,
            LedgerRequest::RegisterNonCatalogBooks {
                book_ids: vec!["noncat-book-1".into()],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(reg, LedgerResponse::Ok { .. }));
        match handle_ledger_request(
            peer,
            LedgerRequest::QueryDetails { peer: None },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::Details {
                active_vesting_batches,
                pending_demand_books,
                ..
            } => {
                assert_eq!(active_vesting_batches, 0);
                assert_eq!(pending_demand_books, 1);
            }
            other => panic!("unexpected details: {other:?}"),
        }

        // Catalog-matched single book: ClaimCatalogImport immediately creates a batch.
        let cat = handle_ledger_request(
            peer,
            LedgerRequest::ClaimCatalogImport {
                books: vec![(
                    "cat-book-1".into(),
                    "11111111111111111111111111111111".into(),
                )],
            },
            &mut engine,
            &mut challenges,
            &path,
        );
        assert!(matches!(
            cat,
            LedgerResponse::ImportGrant {
                granted: true,
                book_count: 1,
                ..
            }
        ));
        match handle_ledger_request(
            peer,
            LedgerRequest::QueryDetails { peer: None },
            &mut engine,
            &mut challenges,
            &path,
        ) {
            LedgerResponse::Details {
                active_vesting_batches,
                pending_demand_books,
                vesting_paid_units,
                ..
            } => {
                assert_eq!(active_vesting_batches, 1);
                assert_eq!(pending_demand_books, 1);
                assert_eq!(
                    vesting_paid_units,
                    arcanet_ledger::ArcParams::testnet().import_immediate_units
                );
            }
            other => panic!("unexpected details: {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

