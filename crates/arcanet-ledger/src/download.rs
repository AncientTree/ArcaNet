//! Download escrow, buyer-signed chunk acknowledgements and settlement.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::lottery::download_split;
use crate::params::ArcParams;
use crate::rng::Rng;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadEscrow {
    pub download_id: String,
    pub buyer: String,
    pub book_size: u64,
    pub price_units: u64,
    /// Optional canonical book_id; on successful settlement it counts as a
    /// paid demand download for the non-catalogue import unlock track.
    #[serde(default)]
    pub book_id: Option<String>,
}

/// Buyer-signed acknowledgement of one delivered chunk.
///
/// Phase 0 models the signature as an opaque field; the ledger validates the
/// buyer identity/signature before accepting an ack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuyerChunkAck {
    pub download_id: String,
    pub buyer: String,
    pub chunk_id: String,
    pub provider_id: String,
    pub bytes: u64,
    pub buyer_signature: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementOutcome {
    pub provider_payouts: BTreeMap<String, u64>,
    pub random_peer: Option<(String, u64)>,
    pub random_relay: Option<(String, u64)>,
    pub burned_units: u64,
    pub refund_units: u64,
}

impl SettlementOutcome {
    pub fn total_units(&self) -> u64 {
        self.provider_payouts.values().sum::<u64>()
            + self.random_peer.as_ref().map(|x| x.1).unwrap_or(0)
            + self.random_relay.as_ref().map(|x| x.1).unwrap_or(0)
            + self.burned_units
            + self.refund_units
    }
}

fn valid_acks<'a>(
    escrow: &DownloadEscrow,
    acks: &'a [BuyerChunkAck],
) -> Result<Vec<&'a BuyerChunkAck>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for ack in acks {
        if ack.download_id != escrow.download_id {
            return Err("ack download_id mismatch".into());
        }
        if ack.buyer != escrow.buyer {
            return Err("ack buyer mismatch".into());
        }
        if ack.bytes == 0 || ack.provider_id.is_empty() || ack.chunk_id.is_empty() {
            return Err("invalid ack fields".into());
        }
        if ack.buyer_signature.is_empty() {
            return Err("missing buyer signature".into());
        }
        if seen.insert((ack.chunk_id.clone(), ack.provider_id.clone())) {
            out.push(ack);
        }
    }
    Ok(out)
}

fn proportional_split(total: u64, weights: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    let sum: u128 = weights.values().map(|w| *w as u128).sum();
    if total == 0 || sum == 0 {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    let mut allocated = 0u64;
    let entries: Vec<(&String, &u64)> = weights.iter().collect();
    for (idx, (key, weight)) in entries.iter().enumerate() {
        let share = if idx + 1 == entries.len() {
            total.saturating_sub(allocated)
        } else {
            ((total as u128 * **weight as u128) / sum) as u64
        };
        allocated = allocated.saturating_add(share);
        if share > 0 {
            out.insert((*key).clone(), share);
        }
    }
    out
}

fn pick_random(candidates: &[String], exclude: &str, seed: u64, salt: u64) -> Option<String> {
    let eligible: Vec<&String> = candidates
        .iter()
        .filter(|c| c.as_str() != exclude)
        .collect();
    if eligible.is_empty() {
        return None;
    }
    let idx = Rng::new(seed ^ salt).next_bounded(eligible.len() as u64) as usize;
    Some(eligible[idx].clone())
}

/// Normal successful download settlement: 50% providers / 15% random peer /
/// 5% random relay / 30% burn, with provider shares weighted by valid ack bytes.
pub fn settle_download_success(
    escrow: &DownloadEscrow,
    acks: &[BuyerChunkAck],
    online_peers: &[String],
    online_relays: &[String],
    params: &ArcParams,
    seed: u64,
) -> Result<SettlementOutcome, String> {
    let acks = valid_acks(escrow, acks)?;
    let (provider_pool, peer_pool, relay_pool, base_burn) =
        download_split(escrow.price_units, params);
    let mut weights: BTreeMap<String, u64> = BTreeMap::new();
    for ack in acks {
        *weights.entry(ack.provider_id.clone()).or_insert(0) += ack.bytes;
    }
    let provider_payouts = proportional_split(provider_pool, &weights);
    let provider_paid: u64 = provider_payouts.values().sum();
    let mut burned = base_burn + provider_pool.saturating_sub(provider_paid);
    let random_peer =
        pick_random(online_peers, &escrow.buyer, seed, 0x1111).map(|name| (name, peer_pool));
    if random_peer.is_none() {
        burned += peer_pool;
    }
    let random_relay =
        pick_random(online_relays, &escrow.buyer, seed, 0x2222).map(|name| (name, relay_pool));
    if random_relay.is_none() {
        burned += relay_pool;
    }
    let outcome = SettlementOutcome {
        provider_payouts,
        random_peer,
        random_relay,
        burned_units: burned,
        refund_units: 0,
    };
    debug_assert_eq!(outcome.total_units(), escrow.price_units);
    Ok(outcome)
}

/// Timeout settlement when the buyer never submits final settlement.
/// - incomplete or zero delivery (`delivered_bytes < escrow.book_size`): full refund;
/// - complete delivery (`delivered_bytes >= escrow.book_size`) without final settlement:
///   providers split the 50% provider pool by bytes and remaining escrow is burned.
pub fn settle_download_timeout(
    escrow: &DownloadEscrow,
    acks: &[BuyerChunkAck],
    params: &ArcParams,
) -> Result<SettlementOutcome, String> {
    let acks = valid_acks(escrow, acks)?;
    let mut weights: BTreeMap<String, u64> = BTreeMap::new();
    let mut delivered_bytes = 0u64;
    for ack in &acks {
        *weights.entry(ack.provider_id.clone()).or_insert(0) += ack.bytes;
        delivered_bytes = delivered_bytes.saturating_add(ack.bytes);
    }
    if acks.is_empty() || delivered_bytes < escrow.book_size {
        return Ok(SettlementOutcome {
            refund_units: escrow.price_units,
            ..Default::default()
        });
    }
    let (provider_pool, _, _, _) = download_split(escrow.price_units, params);
    let provider_payouts = proportional_split(provider_pool, &weights);
    let paid: u64 = provider_payouts.values().sum();
    let burned = escrow.price_units.saturating_sub(paid);
    Ok(SettlementOutcome {
        provider_payouts,
        burned_units: burned,
        refund_units: 0,
        ..Default::default()
    })
}
