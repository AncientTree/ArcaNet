//! Storage whitelist: only legal manifests/placement chunks count for rewards.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegalManifest {
    /// chunk_id -> canonical byte size (self-reported sizes are never trusted)
    pub chunks: BTreeMap<String, u64>,
    /// chunk_id -> peers permitted to hold this chunk by deterministic placement.
    pub allowed_holders: BTreeMap<String, Vec<String>>,
}

/// Decode a 64-character lowercase hex BLAKE3 chunk id into raw bytes.
pub fn decode_chunk_id_bytes(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// Encode raw chunk-id bytes as lowercase 64-character hex.
pub fn encode_chunk_id_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StorageRegistry {
    manifests: BTreeMap<String, LegalManifest>,
    /// Derived index for compact inventory uploads. Rebuilt lazily and never
    /// persisted (the manifests above are the source of truth).
    #[serde(skip)]
    unrestricted_index: Vec<([u8; 32], u64)>,
    #[serde(skip)]
    restricted_index: HashMap<[u8; 32], Vec<(u64, Vec<String>)>>,
    #[serde(skip)]
    index_ready: bool,
}

impl LegalManifest {
    /// Bytes credited to `peer` for `chunk_id`.
    ///
    /// An empty `allowed_holders` list means no static holder restriction:
    /// any peer that stores the chunk and passes the random proof challenge
    /// counts. Non-empty lists remain supported for explicitly restricted
    /// testnet placement.
    pub fn chunk_bytes_for(&self, chunk_id: &str, peer: &str) -> Option<u64> {
        let bytes = *self.chunks.get(chunk_id)?;
        match self.allowed_holders.get(chunk_id) {
            Some(holders) if !holders.is_empty() && !holders.iter().any(|h| h == peer) => None,
            _ => Some(bytes),
        }
    }
}

impl StorageRegistry {
    pub fn register_manifest(&mut self, manifest_id: impl Into<String>, manifest: LegalManifest) {
        self.manifests.insert(manifest_id.into(), manifest);
        self.index_ready = false;
    }

    pub fn manifest(&self, manifest_id: &str) -> Option<&LegalManifest> {
        self.manifests.get(manifest_id)
    }

    /// Build the compact-inventory lookup index on first use after loading or
    /// registering manifests.
    pub fn ensure_chunk_index(&mut self) {
        if self.index_ready {
            return;
        }
        let mut unrestricted: Vec<([u8; 32], u64)> = Vec::new();
        let mut restricted: HashMap<[u8; 32], Vec<(u64, Vec<String>)>> = HashMap::new();
        for manifest in self.manifests.values() {
            for (chunk_id, bytes) in &manifest.chunks {
                let Some(id) = decode_chunk_id_bytes(chunk_id) else {
                    continue;
                };
                match manifest.allowed_holders.get(chunk_id) {
                    Some(holders) if !holders.is_empty() => {
                        // Keep only distinct holder sets per chunk to avoid
                        // duplicating the same list for manual whitelist files.
                        let entry = restricted.entry(id).or_default();
                        if !entry.iter().any(|(b, h)| *b == *bytes && *h == *holders) {
                            entry.push((*bytes, holders.clone()));
                        }
                    }
                    _ => unrestricted.push((id, *bytes)),
                }
            }
        }
        unrestricted.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        unrestricted.dedup_by(|a, b| a.0 == b.0);
        self.unrestricted_index = unrestricted;
        self.restricted_index = restricted;
        self.index_ready = true;
    }

    /// Canonical byte size of `chunk_id` if `peer` is allowed to hold it.
    /// Requires `ensure_chunk_index` to have been called.
    pub fn chunk_bytes_for_digest(&self, peer: &str, chunk_id: &[u8; 32]) -> Option<u64> {
        if let Ok(pos) = self
            .unrestricted_index
            .binary_search_by(|(id, _)| id.cmp(chunk_id))
        {
            return Some(self.unrestricted_index[pos].1);
        }
        let entries = self.restricted_index.get(chunk_id)?;
        entries
            .iter()
            .filter(|(_, holders)| holders.is_empty() || holders.iter().any(|h| h == peer))
            .map(|(bytes, _)| *bytes)
            .max()
    }

    /// Free the derived index when no compact inventory upload is in progress.
    pub fn release_chunk_index(&mut self) {
        self.unrestricted_index = Vec::new();
        self.restricted_index = HashMap::new();
        self.index_ready = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryEntry {
    pub manifest_id: String,
    pub chunk_id: String,
    pub bytes: u64,
}

/// Sum the byte sizes that are whitelisted for `peer`.
///
/// A chunk only counts when its manifest is registered, it belongs to that
/// manifest, the peer is in the deterministic placement list, and the
/// registry-provided canonical size is used (inventory byte claims are ignored).
pub fn verify_storage_weight(
    peer: &str,
    inventory: &[InventoryEntry],
    registry: &StorageRegistry,
) -> u64 {
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut total = 0u64;
    for entry in inventory {
        if !seen.insert((entry.manifest_id.as_str(), entry.chunk_id.as_str())) {
            continue;
        }
        let Some(manifest) = registry.manifest(&entry.manifest_id) else {
            continue;
        };
        if let Some(canonical_bytes) = manifest.chunk_bytes_for(&entry.chunk_id, peer) {
            total = total.saturating_add(canonical_bytes);
        }
        let _ = entry.bytes;
    }
    total
}
