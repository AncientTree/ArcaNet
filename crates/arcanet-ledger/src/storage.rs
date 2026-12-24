//! Storage whitelist: only legal manifests/placement chunks count for rewards.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegalManifest {
    /// chunk_id -> canonical byte size (self-reported sizes are never trusted)
    pub chunks: BTreeMap<String, u64>,
    /// chunk_id -> peers permitted to hold this chunk by deterministic placement.
    pub allowed_holders: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StorageRegistry {
    manifests: BTreeMap<String, LegalManifest>,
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
    }

    pub fn manifest(&self, manifest_id: &str) -> Option<&LegalManifest> {
        self.manifests.get(manifest_id)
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
