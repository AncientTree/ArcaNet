//! Phase-1 in-process ledger engine and append-only event log.
//!
//! Transport/relay protocol wiring is intentionally separate; this module
//! gives the relay a deterministic, persistable state machine to call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::catalog::CatalogSnapshot;
use crate::download::{
    settle_download_success, settle_download_timeout, BuyerChunkAck, DownloadEscrow,
    SettlementOutcome,
};
use crate::ledger::{Ledger, LedgerError};
use crate::lottery::{plan_online_epoch, plan_storage_epoch, OnlineEpochPlan, StorageEpochPlan};
use crate::params::ArcParams;
use crate::storage::{
    encode_chunk_id_hex, verify_storage_weight, InventoryEntry, LegalManifest, StorageRegistry,
};
use crate::units::percent_u64;
use crate::vesting::{
    process_vesting_period, BookDemandTracker, ImportBatch, ImportRewardGrant, VestingOutcome,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountInfo {
    pub is_relay: bool,
    pub registered_slot: u64,
    pub heartbeat_slots: BTreeSet<u64>,
    /// Cumulative validated online minutes (5 per unique heartbeat slot).
    #[serde(default)]
    pub online_minutes_total: u64,
    #[serde(default)]
    pub last_transfer_slot: Option<u64>,
    #[serde(default)]
    pub transfer_day: u64,
    #[serde(default)]
    pub transfer_day_sent_units: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferReceipt {
    pub from: String,
    pub to: String,
    pub amount_units: u64,
    pub net_units: u64,
    pub tax_burned_units: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadState {
    pub escrow: DownloadEscrow,
    pub acks: Vec<BuyerChunkAck>,
    /// Relay wall-clock time when the escrow was opened.
    #[serde(default)]
    pub opened_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: u64,
    pub prev_hash: String,
    pub kind: String,
    pub detail: serde_json::Value,
    pub hash: String,
}

/// One balance-changing entry in an account's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHistoryEntry {
    pub kind: String,
    /// Positive for credits/rewards, negative for escrow/transfers.
    pub delta_units: i64,
    pub balance_after_units: u64,
    #[serde(default)]
    pub detail: serde_json::Value,
    /// Unix timestamp (seconds) when the entry was recorded by the relay.
    #[serde(default)]
    pub timestamp_unix: u64,
}

/// Keep the most recent N entries per account in the persisted ledger state.
pub const ACCOUNT_HISTORY_LIMIT: usize = 2000;

/// Maximum number of chunk ids accepted in one streaming inventory sync.
const MAX_COMPACT_INVENTORY_CHUNKS: usize = 4_000_000;
/// Maximum chunk ids in a single inventory batch request (512 KiB payload).
pub const MAX_INVENTORY_BATCH_CHUNKS: usize = 16_384;

/// Verified compact inventory for a peer: whitelisted chunk ids (raw 32-byte
/// BLAKE3 digests) and their canonical total bytes.
#[derive(Debug, Clone, Default)]
pub struct VerifiedInventory {
    pub chunks: Vec<([u8; 32], u64)>,
    pub weight_bytes: u64,
}

#[derive(Debug, Clone, Default)]
struct InventoryUpload {
    sync_id: u64,
    next_seq: u64,
    chunks: Vec<([u8; 32], u64)>,
}

/// Result of one compact inventory batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InventoryBatchAck {
    pub done: bool,
    pub legal_chunks: usize,
    pub weight_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEngine {
    pub params: ArcParams,
    pub network_id: String,
    pub genesis_hash: String,
    pub ledger: Ledger,
    pub accounts: BTreeMap<String, AccountInfo>,
    #[serde(default)]
    pub faucet_claimed: BTreeSet<String>,
    pub catalog: Option<CatalogSnapshot>,
    pub storage_registry: StorageRegistry,
    pub inventories: BTreeMap<String, Vec<InventoryEntry>>,
    /// Memory-only verified compact inventories. Peers resubmit after a relay
    /// restart/reconnect, so this is never serialized into state.json.
    #[serde(skip)]
    pub compact_inventories: BTreeMap<String, VerifiedInventory>,
    #[serde(skip)]
    inventory_uploads: BTreeMap<String, InventoryUpload>,
    /// peer -> last hour whose storage proof passed (exclusive end hour).
    pub storage_valid_until_hour: BTreeMap<String, u64>,
    pub import_batches: BTreeMap<String, ImportBatch>,
    pub demand: BTreeMap<String, BookDemandTracker>,
    pub rewarded_books: BTreeSet<String>,
    pub downloads: BTreeMap<String, DownloadState>,
    pub online_carry_units: u64,
    pub storage_carry_units: u64,
    pub burned_unissued_units: u64,
    /// Unordered account pairs that have ever transferred to each other.
    #[serde(default)]
    pub transfer_links: BTreeSet<(String, String)>,
    /// Per-account balance change history (bounded per account).
    #[serde(default)]
    pub account_history: BTreeMap<String, Vec<AccountHistoryEntry>>,
    pub events: Vec<EventRecord>,
}

impl LedgerEngine {
    pub fn new(params: ArcParams, genesis_seed: u64) -> Result<Self, String> {
        params.validate()?;
        let network_id = params.network_id.clone();
        let genesis_hash = blake3::hash(
            format!("{network_id}:{}:{genesis_seed}", env!("CARGO_PKG_VERSION")).as_bytes(),
        )
        .to_hex()
        .to_string();
        Ok(Self {
            params,
            network_id,
            genesis_hash,
            ledger: Ledger::default(),
            accounts: BTreeMap::new(),
            faucet_claimed: BTreeSet::new(),
            catalog: None,
            storage_registry: StorageRegistry::default(),
            inventories: BTreeMap::new(),
            compact_inventories: BTreeMap::new(),
            inventory_uploads: BTreeMap::new(),
            storage_valid_until_hour: BTreeMap::new(),
            import_batches: BTreeMap::new(),
            demand: BTreeMap::new(),
            rewarded_books: BTreeSet::new(),
            downloads: BTreeMap::new(),
            online_carry_units: 0,
            storage_carry_units: 0,
            burned_unissued_units: 0,
            transfer_links: BTreeSet::new(),
            account_history: BTreeMap::new(),
            events: Vec::new(),
        })
    }

    /// Testnet reset: a fresh ledger state with a new genesis, never touching
    /// book Vault/manifests.
    pub fn reset(&self, genesis_seed: u64) -> Result<Self, String> {
        Self::new(self.params.clone(), genesis_seed)
    }

    pub fn checkpoint_hash(&self) -> String {
        self.events
            .last()
            .map(|e| e.hash.clone())
            .unwrap_or_else(|| self.genesis_hash.clone())
    }

    pub fn event_count(&self) -> u64 {
        self.events.len() as u64
    }

    fn append_event(&mut self, kind: &str, detail: serde_json::Value) {
        let seq = self.events.len() as u64 + 1;
        let prev_hash = self.checkpoint_hash();
        let hash = blake3::hash(format!("{seq}|{prev_hash}|{kind}|{detail}").as_bytes())
            .to_hex()
            .to_string();
        self.events.push(EventRecord {
            seq,
            prev_hash,
            kind: kind.to_string(),
            detail,
            hash,
        });
    }

    pub fn total_burned(&self) -> u64 {
        self.ledger
            .burned()
            .saturating_add(self.burned_unissued_units)
    }

    fn push_history(
        &mut self,
        account: &str,
        kind: &str,
        delta_units: i64,
        detail: serde_json::Value,
    ) {
        if delta_units == 0 {
            return;
        }
        let balance_after_units = self.ledger.balance(account);
        let timestamp_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let entries = self.account_history.entry(account.to_string()).or_default();
        entries.push(AccountHistoryEntry {
            kind: kind.to_string(),
            delta_units,
            balance_after_units,
            detail,
            timestamp_unix,
        });
        if entries.len() > ACCOUNT_HISTORY_LIMIT {
            let drain = entries.len() - ACCOUNT_HISTORY_LIMIT;
            entries.drain(..drain);
        }
    }

    pub fn account_history(&self, peer: &str, limit: usize) -> Vec<AccountHistoryEntry> {
        let Some(entries) = self.account_history.get(peer) else {
            return Vec::new();
        };
        let take = limit.max(1);
        let start = entries.len().saturating_sub(take);
        entries[start..].to_vec()
    }

    fn record_settlement_history(
        &mut self,
        download_id: &str,
        buyer: &str,
        outcome: &SettlementOutcome,
        timeout: bool,
    ) {
        for (provider, units) in &outcome.provider_payouts {
            self.push_history(
                provider,
                "download_provider",
                *units as i64,
                serde_json::json!({"download": download_id, "timeout": timeout}),
            );
        }
        if let Some((peer, units)) = &outcome.random_peer {
            self.push_history(
                peer,
                "download_random_peer",
                *units as i64,
                serde_json::json!({"download": download_id}),
            );
        }
        if let Some((relay, units)) = &outcome.random_relay {
            self.push_history(
                relay,
                "download_random_relay",
                *units as i64,
                serde_json::json!({"download": download_id}),
            );
        }
        if outcome.refund_units > 0 {
            self.push_history(
                buyer,
                "download_refund",
                outcome.refund_units as i64,
                serde_json::json!({"download": download_id, "timeout": timeout}),
            );
        }
    }

    pub fn register_account(&mut self, peer: &str, is_relay: bool, slot: u64) {
        self.accounts
            .entry(peer.to_string())
            .or_insert(AccountInfo {
                is_relay,
                registered_slot: slot,
                heartbeat_slots: BTreeSet::new(),
                online_minutes_total: 0,
                last_transfer_slot: None,
                transfer_day: 0,
                transfer_day_sent_units: 0,
            });
    }

    /// Transfer ARC between registered accounts, burning the configured tax.
    /// Enforces cooldown, daily outbound limit and minimum sender account age.
    pub fn transfer(
        &mut self,
        from: &str,
        to: &str,
        amount_units: u64,
        now_slot: u64,
    ) -> Result<TransferReceipt, String> {
        if amount_units == 0 {
            return Err("transfer amount must be non-zero".into());
        }
        if from == to {
            return Err("cannot transfer to self".into());
        }
        let Some(from_account) = self.accounts.get(from) else {
            return Err("sender not registered".into());
        };
        if !self.accounts.contains_key(to) {
            return Err("recipient not registered".into());
        }
        if now_slot
            < from_account
                .registered_slot
                .saturating_add(self.params.transfer_min_account_age_slots)
        {
            return Err("sender account is too new to transfer".into());
        }
        if let Some(last) = from_account.last_transfer_slot {
            if now_slot < last.saturating_add(self.params.transfer_min_interval_slots) {
                return Err("transfer cooldown active".into());
            }
        }
        let day = now_slot / 288;
        let sent_today = if from_account.transfer_day == day {
            from_account.transfer_day_sent_units
        } else {
            0
        };
        let new_sent = sent_today
            .checked_add(amount_units)
            .ok_or("transfer amount overflow")?;
        if new_sent > self.params.transfer_daily_limit_units {
            return Err("daily transfer limit exceeded".into());
        }
        let tax = percent_u64(amount_units, self.params.transfer_tax_percent);
        let net = amount_units.saturating_sub(tax);
        self.ledger
            .transfer_with_burn(from, to, net, tax)
            .map_err(|e| e.to_string())?;
        self.push_history(
            from,
            "transfer_out",
            -(amount_units.min(i64::MAX as u64) as i64),
            serde_json::json!({"to": to, "net": net, "tax": tax}),
        );
        self.push_history(
            to,
            "transfer_in",
            net.min(i64::MAX as u64) as i64,
            serde_json::json!({"from": from, "tax": tax}),
        );
        if let Some(account) = self.accounts.get_mut(from) {
            account.last_transfer_slot = Some(now_slot);
            account.transfer_day = day;
            account.transfer_day_sent_units = new_sent;
        }
        let pair = if from < to {
            (from.to_string(), to.to_string())
        } else {
            (to.to_string(), from.to_string())
        };
        self.transfer_links.insert(pair);
        self.append_event(
            "transfer",
            serde_json::json!({
                "from": from,
                "to": to,
                "amount": amount_units,
                "net": net,
                "tax": tax,
            }),
        );
        Ok(TransferReceipt {
            from: from.to_string(),
            to: to.to_string(),
            amount_units,
            net_units: net,
            tax_burned_units: tax,
        })
    }

    pub fn are_transfer_linked(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let pair = if a < b {
            (a.to_string(), b.to_string())
        } else {
            (b.to_string(), a.to_string())
        };
        self.transfer_links.contains(&pair)
    }

    pub fn faucet(&mut self, peer: &str, amount: u64) -> Result<(), String> {
        if !self.accounts.contains_key(peer) {
            return Err("account not registered".into());
        }
        if !self.faucet_claimed.insert(peer.to_string()) {
            return Err("faucet already claimed".into());
        }
        self.ledger
            .mint(peer, amount)
            .map_err(|e: LedgerError| e.to_string())?;
        self.push_history(
            peer,
            "faucet",
            amount.min(i64::MAX as u64) as i64,
            serde_json::json!({}),
        );
        self.append_event(
            "faucet",
            serde_json::json!({"peer": peer, "amount": amount}),
        );
        Ok(())
    }

    pub fn heartbeat(&mut self, peer: &str, slot: u64) -> bool {
        let Some(account) = self.accounts.get_mut(peer) else {
            return false;
        };
        if account.is_relay {
            // Relays are also participants in the online lottery.
        }
        if account.heartbeat_slots.insert(slot) {
            account.online_minutes_total = account.online_minutes_total.saturating_add(5);
        }
        // Bound memory to ~24h of 5-minute slots.
        while account
            .heartbeat_slots
            .first()
            .is_some_and(|first| *first + 288 < slot)
        {
            account.heartbeat_slots.pop_first();
        }
        true
    }

    pub fn online_minutes_in_window(&self, peer: &str, now_slot: u64) -> u64 {
        let Some(account) = self.accounts.get(peer) else {
            return 0;
        };
        let window_slots = self.params.storage_window_minutes / 5;
        let start = now_slot.saturating_sub(window_slots.saturating_sub(1));
        let slots = account.heartbeat_slots.range(start..=now_slot).count() as u64;
        slots.saturating_mul(5)
    }

    /// Peers/relays with a heartbeat in the current or previous 5-minute slot.
    pub fn online_eligible(&self, now_slot: u64) -> Vec<String> {
        self.accounts
            .iter()
            .filter(|(_, account)| {
                account
                    .heartbeat_slots
                    .range(now_slot.saturating_sub(1)..=now_slot)
                    .next()
                    .is_some()
            })
            .map(|(peer, _)| peer.clone())
            .collect()
    }

    pub fn run_online_reward(
        &mut self,
        eligible: &[String],
        seed: u64,
        raw_daily_total_units: u128,
    ) -> Result<OnlineEpochPlan, String> {
        let plan = plan_online_epoch(
            eligible.len(),
            &self.params,
            seed,
            self.online_carry_units,
            raw_daily_total_units,
        );
        let mut winner_peers = Vec::new();
        for idx in &plan.winner_indices {
            let Some(peer) = eligible.get(*idx) else {
                continue;
            };
            if plan.prize_per_winner_units > 0 {
                self.ledger
                    .mint(peer, plan.prize_per_winner_units)
                    .map_err(|e| e.to_string())?;
                self.push_history(
                    peer,
                    "online_lottery",
                    plan.prize_per_winner_units.min(i64::MAX as u64) as i64,
                    serde_json::json!({
                        "seed": seed,
                        "eligible": plan.eligible,
                        "winners": plan.winners,
                    }),
                );
            }
            winner_peers.push(peer.clone());
        }
        self.online_carry_units = plan.carry_units;
        self.append_event(
            "online_lottery",
            serde_json::json!({
                "eligible": plan.eligible,
                "winners": plan.winners,
                "winner_peers": winner_peers,
                "prize": plan.prize_per_winner_units,
                "paid": plan.paid_units,
                "carry": plan.carry_units,
            }),
        );
        Ok(plan)
    }

    pub fn set_catalog(&mut self, snapshot: CatalogSnapshot) {
        self.append_event(
            "catalog_update",
            serde_json::json!({"version": snapshot.version, "root": snapshot.root, "len": snapshot.len()}),
        );
        self.catalog = Some(snapshot);
    }

    pub fn register_manifest(&mut self, manifest_id: &str, manifest: LegalManifest) {
        self.storage_registry
            .register_manifest(manifest_id, manifest);
    }

    pub fn submit_inventory(&mut self, peer: &str, entries: Vec<InventoryEntry>) {
        self.compact_inventories.remove(peer);
        self.inventories.insert(peer.to_string(), entries);
    }

    /// Append one streaming inventory batch. `data` is a concatenation of
    /// 32-byte BLAKE3 chunk digests. Chunks not in any registered manifest are
    /// ignored immediately; on the final batch the verified set replaces the
    /// peer's previous compact inventory.
    pub fn submit_inventory_batch(
        &mut self,
        peer: &str,
        sync_id: u64,
        seq: u64,
        data: &[u8],
        done: bool,
    ) -> Result<InventoryBatchAck, String> {
        if !data.len().is_multiple_of(32) {
            return Err("inventory batch not aligned to 32-byte chunk ids".into());
        }
        let batch_chunks = data.len() / 32;
        if batch_chunks > MAX_INVENTORY_BATCH_CHUNKS {
            return Err("inventory batch too large".into());
        }
        let same_sync = self
            .inventory_uploads
            .get(peer)
            .is_some_and(|upload| upload.sync_id == sync_id);
        if !same_sync {
            if seq != 0 {
                return Err("inventory sync unknown; expected seq 0".into());
            }
            self.inventory_uploads.insert(
                peer.to_string(),
                InventoryUpload {
                    sync_id,
                    next_seq: 0,
                    chunks: Vec::new(),
                },
            );
        }
        let upload = self
            .inventory_uploads
            .get_mut(peer)
            .ok_or_else(|| "inventory upload state missing".to_string())?;
        if upload.next_seq != seq {
            return Err(format!(
                "inventory sequence mismatch: expected {}, got {seq}",
                upload.next_seq
            ));
        }
        if upload.chunks.len() + batch_chunks > MAX_COMPACT_INVENTORY_CHUNKS {
            return Err("inventory too large".into());
        }
        self.storage_registry.ensure_chunk_index();
        let registry = &self.storage_registry;
        let upload = self
            .inventory_uploads
            .get_mut(peer)
            .ok_or_else(|| "inventory upload state missing".to_string())?;
        for chunk in data.as_chunks::<32>().0 {
            if let Some(bytes) = registry.chunk_bytes_for_digest(peer, chunk) {
                upload.chunks.push((*chunk, bytes));
            }
        }
        upload.next_seq = seq + 1;
        let staged = upload.chunks.len();
        if !done {
            return Ok(InventoryBatchAck {
                done: false,
                legal_chunks: staged,
                weight_bytes: 0,
            });
        }
        let upload = self
            .inventory_uploads
            .remove(peer)
            .ok_or_else(|| "inventory upload state missing".to_string())?;
        let mut chunks = upload.chunks;
        // Deduplicate by chunk id, keeping the largest canonical size if a
        // chunk appears in more than one manifest.
        chunks.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        chunks.dedup_by(|a, b| a.0 == b.0);
        let weight_bytes = chunks
            .iter()
            .fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
        let legal_chunks = chunks.len();
        self.compact_inventories.insert(
            peer.to_string(),
            VerifiedInventory {
                chunks,
                weight_bytes,
            },
        );
        // New compact flow supersedes the legacy small inventory.
        self.inventories.remove(peer);
        if self.inventory_uploads.is_empty() {
            self.storage_registry.release_chunk_index();
        }
        Ok(InventoryBatchAck {
            done: true,
            legal_chunks,
            weight_bytes,
        })
    }

    /// Whitelisted inventory weight for a peer, preferring the compact flow.
    pub fn peer_storage_weight(&self, peer: &str) -> u64 {
        if let Some(inventory) = self.compact_inventories.get(peer) {
            return inventory.weight_bytes;
        }
        self.inventories
            .get(peer)
            .map(|entries| verify_storage_weight(peer, entries, &self.storage_registry))
            .unwrap_or(0)
    }

    pub fn compact_inventory_chunk_count(&self, peer: &str) -> usize {
        self.compact_inventories
            .get(peer)
            .map(|inventory| inventory.chunks.len())
            .unwrap_or(0)
    }

    pub fn compact_inventory_chunk_at(&self, peer: &str, index: usize) -> Option<[u8; 32]> {
        self.compact_inventories
            .get(peer)?
            .chunks
            .get(index)
            .map(|(chunk_id, _)| *chunk_id)
    }

    fn legacy_whitelisted_chunks(&self, peer: &str) -> Vec<String> {
        let Some(entries) = self.inventories.get(peer) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries {
            let Some(manifest) = self.storage_registry.manifest(&entry.manifest_id) else {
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

    /// Number of whitelisted chunks attributed to `peer`, preferring the
    /// compact inventory and falling back to legacy inventory entries.
    pub fn peer_storage_chunk_count(&self, peer: &str) -> usize {
        if let Some(inventory) = self.compact_inventories.get(peer) {
            return inventory.chunks.len();
        }
        self.legacy_whitelisted_chunks(peer).len()
    }

    /// Hex chunk id at `index` for issuing a storage challenge.
    pub fn peer_storage_chunk_id(&self, peer: &str, index: usize) -> Option<String> {
        if let Some(inventory) = self.compact_inventories.get(peer) {
            return inventory
                .chunks
                .get(index)
                .map(|(chunk_id, _)| encode_chunk_id_hex(chunk_id));
        }
        self.legacy_whitelisted_chunks(peer).get(index).cloned()
    }

    /// Drop an incomplete streaming upload (e.g. peer disconnected).
    pub fn abort_inventory_upload(&mut self, peer: &str) {
        if self.inventory_uploads.remove(peer).is_some()
            && self.inventory_uploads.is_empty()
        {
            self.storage_registry.release_chunk_index();
        }
    }

    /// Record result of the periodic storage challenge. `valid_until_hour` is
    /// an exclusive hour bound for which the proof remains valid.
    pub fn record_storage_challenge(&mut self, peer: &str, valid_until_hour: u64, passed: bool) {
        if passed {
            self.storage_valid_until_hour
                .insert(peer.to_string(), valid_until_hour);
        } else {
            self.storage_valid_until_hour.remove(peer);
        }
    }

    pub fn eligible_storage_weights(&self, now_slot: u64, now_hour: u64) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        for (peer, account) in &self.accounts {
            if account.is_relay {
                continue;
            }
            if self.online_minutes_in_window(peer, now_slot)
                <= self.params.storage_min_online_minutes
            {
                continue;
            }
            if self
                .storage_valid_until_hour
                .get(peer)
                .is_none_or(|until| *until <= now_hour)
            {
                continue;
            }
            let bytes = if let Some(inventory) = self.compact_inventories.get(peer) {
                inventory.weight_bytes
            } else {
                let Some(inventory) = self.inventories.get(peer) else {
                    continue;
                };
                verify_storage_weight(peer, inventory, &self.storage_registry)
            };
            if bytes > 0 {
                out.push((peer.clone(), bytes));
            }
        }
        out
    }

    pub fn run_storage_reward(
        &mut self,
        now_slot: u64,
        now_hour: u64,
        seed: u64,
        raw_daily_total_units: u128,
    ) -> Result<StorageEpochPlan, String> {
        let eligible = self.eligible_storage_weights(now_slot, now_hour);
        let weights: Vec<u64> = eligible.iter().map(|(_, w)| *w).collect();
        let plan = plan_storage_epoch(
            &weights,
            &self.params,
            seed,
            self.storage_carry_units,
            raw_daily_total_units,
        );
        let mut payout_map = BTreeMap::new();
        for (idx, units) in &plan.payouts {
            if let Some((peer, _)) = eligible.get(*idx) {
                self.ledger.mint(peer, *units).map_err(|e| e.to_string())?;
                self.push_history(
                    peer,
                    "storage_reward",
                    (*units).min(i64::MAX as u64) as i64,
                    serde_json::json!({"hour": now_hour, "atoms": plan.atoms}),
                );
                payout_map.insert(peer.clone(), *units);
            }
        }
        self.storage_carry_units = plan.carry_units;
        self.append_event(
            "storage_reward",
            serde_json::json!({
                "eligible_peers": eligible.len(),
                "atoms": plan.atoms,
                "pool": plan.pool_units,
                "carry": plan.carry_units,
                "payouts": payout_map,
            }),
        );
        Ok(plan)
    }

    pub fn claim_catalog_import(
        &mut self,
        batch_id: &str,
        importer: &str,
        books: &[(String, String)],
        start_online_minutes: u64,
    ) -> Result<Option<ImportRewardGrant>, String> {
        if self.import_batches.contains_key(batch_id) {
            return Err("batch already exists".into());
        }
        let Some(catalog) = &self.catalog else {
            return Ok(None);
        };
        let mut eligible_count = 0u64;
        let mut claimed_books = Vec::new();
        for (book_id, md5) in books {
            if self.rewarded_books.contains(book_id) || !catalog.contains_md5(md5) {
                continue;
            }
            if claimed_books.iter().any(|b: &String| b == book_id) {
                continue;
            }
            claimed_books.push(book_id.clone());
            eligible_count += 1;
        }
        if eligible_count == 0 {
            return Ok(None);
        }
        let grant = ImportBatch::grant(
            batch_id,
            importer,
            eligible_count,
            true,
            start_online_minutes,
            &self.params,
        );
        if grant.immediate_units > 0 {
            self.ledger
                .mint(importer, grant.immediate_units)
                .map_err(|e| e.to_string())?;
            self.push_history(
                importer,
                "import_immediate",
                grant.immediate_units.min(i64::MAX as u64) as i64,
                serde_json::json!({"batch": batch_id, "books": eligible_count}),
            );
        }
        for book in &claimed_books {
            self.rewarded_books.insert(book.clone());
        }
        self.import_batches
            .insert(batch_id.to_string(), grant.batch.clone());
        self.append_event(
            "import_catalog_grant",
            serde_json::json!({
                "batch": batch_id,
                "importer": importer,
                "books": eligible_count,
                "immediate": grant.immediate_units,
            }),
        );
        Ok(Some(grant))
    }

    pub fn register_non_catalog_candidate(&mut self, book_id: &str, importer: &str) {
        if self.rewarded_books.contains(book_id) {
            return;
        }
        self.demand
            .entry(book_id.to_string())
            .or_insert_with(|| BookDemandTracker::new(book_id, importer));
    }

    pub fn record_demand_download(
        &mut self,
        book_id: &str,
        buyer: &str,
        associated: bool,
        batch_id: &str,
        start_online_minutes: u64,
    ) -> Result<Option<ImportRewardGrant>, String> {
        if self.import_batches.contains_key(batch_id) {
            return Err("batch already exists".into());
        }
        let Some(tracker) = self.demand.get_mut(book_id) else {
            return Ok(None);
        };
        let importer = tracker.importer.clone();
        let unlocked = tracker.record_paid_download(buyer, associated, &self.params);
        if !unlocked || self.rewarded_books.contains(book_id) {
            return Ok(None);
        }
        let grant = ImportBatch::grant(
            batch_id,
            &importer,
            1,
            false,
            start_online_minutes,
            &self.params,
        );
        if grant.immediate_units > 0 {
            self.ledger
                .mint(&importer, grant.immediate_units)
                .map_err(|e| e.to_string())?;
            self.push_history(
                &importer,
                "import_unlock",
                grant.immediate_units.min(i64::MAX as u64) as i64,
                serde_json::json!({"batch": batch_id, "book": book_id}),
            );
        }
        self.rewarded_books.insert(book_id.to_string());
        self.import_batches
            .insert(batch_id.to_string(), grant.batch.clone());
        self.append_event(
            "import_non_catalog_unlock",
            serde_json::json!({"batch": batch_id, "book": book_id, "importer": importer}),
        );
        Ok(Some(grant))
    }

    pub fn online_minutes_total(&self, peer: &str) -> u64 {
        self.accounts
            .get(peer)
            .map(|account| account.online_minutes_total)
            .unwrap_or(0)
    }

    /// Process every vesting batch whose importer has completed the next
    /// cumulative 4-hour online opportunity.
    pub fn process_due_vesting(
        &mut self,
        now_hour: u64,
        seed: u64,
    ) -> Vec<(String, String, VestingOutcome)> {
        let period_minutes = self.params.import_period_online_hours.saturating_mul(60);
        let due: Vec<String> = self
            .import_batches
            .iter()
            .filter_map(|(batch_id, batch)| {
                if batch.completed {
                    return None;
                }
                let online = self.online_minutes_total(&batch.importer);
                let due_at = batch
                    .start_online_minutes
                    .saturating_add(period_minutes.saturating_mul(batch.opportunities as u64 + 1));
                (online >= due_at).then(|| batch_id.clone())
            })
            .collect();
        let mut results = Vec::new();
        for batch_id in due {
            let Some(batch) = self.import_batches.get(&batch_id) else {
                continue;
            };
            let importer = batch.importer.clone();
            let audit_passed = self
                .storage_valid_until_hour
                .get(&importer)
                .is_some_and(|until| *until > now_hour);
            let digest = blake3::hash(batch_id.as_bytes());
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&digest.as_bytes()[..8]);
            let roll = (seed ^ u64::from_le_bytes(bytes)) % 100;
            match self.process_vesting(&batch_id, roll, audit_passed) {
                Ok(outcome) => {
                    if let Some(batch) = self.import_batches.get_mut(&batch_id) {
                        batch.opportunities = batch.opportunities.saturating_add(1);
                    }
                    results.push((batch_id, importer, outcome));
                }
                Err(e) => {
                    self.append_event(
                        "import_vesting_error",
                        serde_json::json!({"batch": batch_id, "error": e}),
                    );
                }
            }
        }
        results
    }

    pub fn process_vesting(
        &mut self,
        batch_id: &str,
        roll_0_99: u64,
        audit_passed: bool,
    ) -> Result<VestingOutcome, String> {
        let Some(batch) = self.import_batches.get_mut(batch_id) else {
            return Err("batch not found".into());
        };
        let outcome = process_vesting_period(batch, &self.params, roll_0_99, audit_passed);
        let importer = batch.importer.clone();
        if outcome.paid_units > 0 {
            self.ledger
                .mint(&importer, outcome.paid_units)
                .map_err(|e| e.to_string())?;
            self.push_history(
                &importer,
                "import_vesting",
                outcome.paid_units.min(i64::MAX as u64) as i64,
                serde_json::json!({
                    "batch": batch_id,
                    "burned": outcome.burned_units,
                }),
            );
        }
        if outcome.burned_units > 0 {
            self.burned_unissued_units = self
                .burned_unissued_units
                .saturating_add(outcome.burned_units);
        }
        self.append_event(
            "import_vesting",
            serde_json::json!({
                "batch": batch_id,
                "paid": outcome.paid_units,
                "burned": outcome.burned_units,
                "audit_checked": outcome.audit_checked,
                "audit_passed": outcome.audit_passed,
            }),
        );
        Ok(outcome)
    }

    pub fn open_download(
        &mut self,
        download_id: &str,
        buyer: &str,
        book_size: u64,
        book_id: Option<&str>,
        opened_unix: u64,
    ) -> Result<DownloadEscrow, String> {
        if self.downloads.contains_key(download_id) {
            return Err("download already exists".into());
        }
        if !self.accounts.contains_key(buyer) {
            return Err("buyer not registered".into());
        }
        let price = self.params.price_for_book(book_size);
        self.ledger
            .open_escrow(download_id, buyer, price)
            .map_err(|e| e.to_string())?;
        if price > 0 {
            self.push_history(
                buyer,
                "download_escrow",
                -(price.min(i64::MAX as u64) as i64),
                serde_json::json!({"download": download_id, "price": price}),
            );
        }
        let escrow = DownloadEscrow {
            download_id: download_id.to_string(),
            buyer: buyer.to_string(),
            book_size,
            price_units: price,
            book_id: book_id.map(|id| id.to_string()).filter(|id| !id.is_empty()),
        };
        self.downloads.insert(
            download_id.to_string(),
            DownloadState {
                escrow: escrow.clone(),
                acks: Vec::new(),
                opened_unix,
            },
        );
        self.append_event(
            "download_open",
            serde_json::json!({"download": download_id, "buyer": buyer, "price": price}),
        );
        Ok(escrow)
    }

    pub fn submit_buyer_ack(&mut self, ack: BuyerChunkAck) -> Result<(), String> {
        let Some(state) = self.downloads.get_mut(&ack.download_id) else {
            return Err("download not found".into());
        };
        if ack.buyer != state.escrow.buyer {
            return Err("buyer mismatch".into());
        }
        if state
            .acks
            .iter()
            .any(|a| a.chunk_id == ack.chunk_id && a.provider_id == ack.provider_id)
        {
            return Ok(());
        }
        state.acks.push(ack);
        Ok(())
    }

    pub fn settle_download(
        &mut self,
        download_id: &str,
        online_peers: &[String],
        online_relays: &[String],
        seed: u64,
    ) -> Result<SettlementOutcome, String> {
        let Some(state) = self.downloads.get(download_id).cloned() else {
            return Err("download not found".into());
        };
        let outcome = settle_download_success(
            &state.escrow,
            &state.acks,
            online_peers,
            online_relays,
            &self.params,
            seed,
        )?;
        self.ledger
            .apply_settlement(download_id, &state.escrow.buyer, &outcome)
            .map_err(|e| e.to_string())?;
        self.record_settlement_history(download_id, &state.escrow.buyer, &outcome, false);
        self.downloads.remove(download_id);
        self.append_event(
            "download_settle",
            serde_json::json!({
                "download": download_id,
                "burned": outcome.burned_units,
                "providers": outcome.provider_payouts,
            }),
        );
        Ok(outcome)
    }

    pub fn timeout_download(&mut self, download_id: &str) -> Result<SettlementOutcome, String> {
        let Some(state) = self.downloads.get(download_id).cloned() else {
            return Err("download not found".into());
        };
        let outcome = settle_download_timeout(&state.escrow, &state.acks, &self.params)?;
        self.ledger
            .apply_settlement(download_id, &state.escrow.buyer, &outcome)
            .map_err(|e| e.to_string())?;
        self.record_settlement_history(download_id, &state.escrow.buyer, &outcome, true);
        self.downloads.remove(download_id);
        self.append_event(
            "download_timeout",
            serde_json::json!({
                "download": download_id,
                "burned": outcome.burned_units,
                "refund": outcome.refund_units,
            }),
        );
        Ok(outcome)
    }

    /// Settle downloads whose escrow has been open for at least
    /// `download_timeout_secs` without a buyer settlement. Returns the settled
    /// outcomes; errors are returned per download and leave the escrow intact.
    pub fn timeout_expired_downloads(
        &mut self,
        now_unix: u64,
    ) -> Vec<(String, Result<SettlementOutcome, String>)> {
        let timeout = self.params.download_timeout_secs;
        let expired: Vec<String> = self
            .downloads
            .iter()
            .filter(|(_, state)| {
                state.opened_unix > 0 && now_unix.saturating_sub(state.opened_unix) >= timeout
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut results = Vec::new();
        for download_id in expired {
            let outcome = self.timeout_download(&download_id);
            results.push((download_id, outcome));
        }
        results
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let engine: Self = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        Ok(Some(engine))
    }
}
