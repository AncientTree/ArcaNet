//! Online and storage reward formulas with integer accounting.

use std::collections::BTreeMap;

use crate::params::ArcParams;
use crate::rng::Rng;
use crate::units::{percent_u64, BYTES_PER_1000_MB};

pub fn next_online_interval_secs(seed: u64, params: &ArcParams) -> u64 {
    let span = params
        .online_interval_max_secs
        .saturating_sub(params.online_interval_min_secs)
        .saturating_add(1);
    params.online_interval_min_secs + Rng::new(seed).next_bounded(span)
}

pub fn online_winners_count(eligible: usize, params: &ArcParams) -> usize {
    if eligible == 0 {
        return 0;
    }
    let raw = ((eligible as u128 * params.online_winners_percent as u128 + 50) / 100) as usize;
    raw.max(1).min(eligible)
}

/// Apply a linear daily emission cap: over-cap epochs are scaled uniformly.
pub fn scale_by_daily_cap(raw_amount: u64, raw_daily_total: u128, cap: u64) -> u64 {
    if raw_daily_total <= cap as u128 || raw_daily_total == 0 {
        raw_amount
    } else {
        ((raw_amount as u128 * cap as u128) / raw_daily_total) as u64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineEpochPlan {
    pub interval_secs: u64,
    pub eligible: usize,
    pub winners: usize,
    pub epoch_pool_units: u64,
    pub prize_per_winner_units: u64,
    pub paid_units: u64,
    pub carry_units: u64,
    pub winner_indices: Vec<usize>,
}

pub fn plan_online_epoch(
    eligible: usize,
    params: &ArcParams,
    seed: u64,
    carry_units: u64,
    raw_daily_total_units: u128,
) -> OnlineEpochPlan {
    let interval_secs = next_online_interval_secs(seed, params);
    let winners_count = online_winners_count(eligible, params);
    if eligible == 0 || winners_count == 0 {
        return OnlineEpochPlan {
            interval_secs,
            eligible,
            winners: 0,
            epoch_pool_units: 0,
            prize_per_winner_units: 0,
            paid_units: 0,
            carry_units,
            winner_indices: Vec::new(),
        };
    }
    // Scale the per-epoch pool by the configured average interval so changing
    // the interval does not change the configured daily expectation.
    let avg_interval = params
        .online_interval_min_secs
        .saturating_add(params.online_interval_max_secs)
        / 2;
    let epochs_per_day = if avg_interval == 0 {
        48u128
    } else {
        (86_400u128 / avg_interval as u128).max(1)
    };
    let raw_pool =
        ((eligible as u128 * params.online_daily_expected_units as u128) / epochs_per_day) as u64;
    let pool = scale_by_daily_cap(
        raw_pool,
        raw_daily_total_units,
        params.online_daily_cap_units,
    );
    let available = carry_units.saturating_add(pool);
    let prize = available / winners_count as u64;
    let paid = prize.saturating_mul(winners_count as u64);
    let carry = available.saturating_sub(paid);
    let winner_indices = sample_indices(eligible, winners_count, seed);
    OnlineEpochPlan {
        interval_secs,
        eligible,
        winners: winners_count,
        epoch_pool_units: pool,
        prize_per_winner_units: prize,
        paid_units: paid,
        carry_units: carry,
        winner_indices,
    }
}

fn sample_indices(n: usize, k: usize, seed: u64) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..n).collect();
    let mut rng = Rng::new(seed ^ 0x51a7_7e11);
    for i in 0..k.min(n) {
        let j = i + rng.next_bounded((n - i) as u64) as usize;
        indices.swap(i, j);
    }
    indices.truncate(k);
    indices
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageEpochPlan {
    pub pool_units: u64,
    pub atoms: u64,
    pub carry_units: u64,
    pub payouts: BTreeMap<usize, u64>,
}

/// Weighted storage lottery for one hour. `weights` are verified eligible
/// bytes per peer; the caller must exclude non-whitelisted chunks first.
pub fn plan_storage_epoch(
    weights: &[u64],
    params: &ArcParams,
    seed: u64,
    carry_units: u64,
    raw_daily_total_units: u128,
) -> StorageEpochPlan {
    let total_weight: u128 = weights.iter().map(|w| *w as u128).sum();
    if total_weight == 0 {
        return StorageEpochPlan {
            carry_units,
            ..Default::default()
        };
    }
    let raw_pool = ((params.storage_daily_expected_per_1000mb_units as u128 * total_weight)
        / (BYTES_PER_1000_MB as u128 * 24)) as u64;
    let pool = scale_by_daily_cap(
        raw_pool,
        raw_daily_total_units,
        params.storage_daily_cap_units,
    );
    let available = carry_units.saturating_add(pool);
    let atom = params.storage_atom_units;
    if atom == 0 {
        return StorageEpochPlan {
            pool_units: pool,
            carry_units: available,
            ..Default::default()
        };
    }
    let atoms = available / atom;
    let carry = available % atom;
    let mut rng = Rng::new(seed ^ 0x57a6_6e11);
    let mut payouts: BTreeMap<usize, u64> = BTreeMap::new();
    for _ in 0..atoms {
        let mut target = (rng.next_u64() as u128) % total_weight;
        let mut picked = 0usize;
        for (idx, weight) in weights.iter().enumerate() {
            if target < *weight as u128 {
                picked = idx;
                break;
            }
            target -= *weight as u128;
        }
        *payouts.entry(picked).or_insert(0) += atom;
    }
    StorageEpochPlan {
        pool_units: pool,
        atoms,
        carry_units: carry,
        payouts,
    }
}

/// Helper used by tests and callers checking the 15%/5%/50% download split.
pub fn download_split(price: u64, params: &ArcParams) -> (u64, u64, u64, u64) {
    let provider = percent_u64(price, params.download_provider_percent);
    let peer = percent_u64(price, params.download_random_peer_percent);
    let relay = percent_u64(price, params.download_random_relay_percent);
    let burn = price.saturating_sub(provider + peer + relay);
    (provider, peer, relay, burn)
}
