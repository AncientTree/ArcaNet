//! Configurable ARC economic parameters.

use serde::{Deserialize, Serialize};

use crate::units::{percent_u64, UNITS_PER_ARC};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArcParams {
    pub network_id: String,
    /// Random interval for online lottery: uniform in [min, max] seconds.
    pub online_interval_min_secs: u64,
    pub online_interval_max_secs: u64,
    pub online_winners_percent: u64,
    pub online_daily_expected_units: u64,
    pub online_daily_cap_units: u64,
    pub storage_daily_expected_per_1000mb_units: u64,
    pub storage_daily_cap_units: u64,
    pub storage_atom_units: u64,
    pub storage_min_online_minutes: u64,
    pub storage_window_minutes: u64,
    pub storage_challenge_interval_hours: u64,
    /// Seconds after opening a download escrow before the relay settles it by
    /// timeout using whatever buyer-signed acks were received.
    pub download_timeout_secs: u64,
    /// One-time testnet faucet amount per account.
    pub faucet_units: u64,
    pub import_reward_total_units: u64,
    pub import_immediate_units: u64,
    pub import_vesting_periods: u32,
    pub import_period_online_hours: u64,
    pub import_period_percent: u64,
    pub import_audit_initial_percent: u64,
    pub import_audit_normal_percent: u64,
    pub import_audit_grace_checks: u32,
    pub import_fuse_failures: u32,
    pub import_unlock_downloads: u32,
    pub download_price_units: u64,
    pub download_provider_percent: u64,
    pub download_random_peer_percent: u64,
    pub download_random_relay_percent: u64,
    /// Percentage of each transfer burned as tax.
    pub transfer_tax_percent: u64,
    /// Minimum 5-minute slots between outbound transfers per account.
    pub transfer_min_interval_slots: u64,
    /// Minimum cumulative transfer amount per 288-slot (24h) window.
    pub transfer_daily_limit_units: u64,
    /// Minimum account age in 5-minute slots before sending.
    pub transfer_min_account_age_slots: u64,
}

impl Default for ArcParams {
    fn default() -> Self {
        Self::testnet()
    }
}

impl ArcParams {
    /// Phase-1 testnet defaults (10% of the 3 ARC target).
    pub fn testnet() -> Self {
        Self {
            network_id: "arcanet-testnet-1".to_string(),
            online_interval_min_secs: 29 * 60,
            online_interval_max_secs: 31 * 60,
            online_winners_percent: 20,
            online_daily_expected_units: 30_000_000, // 0.3 ARC
            online_daily_cap_units: 50 * UNITS_PER_ARC,
            storage_daily_expected_per_1000mb_units: 30_000_000, // 0.3 ARC
            storage_daily_cap_units: 100 * UNITS_PER_ARC,
            storage_atom_units: 1_000_000, // 0.01 ARC
            storage_min_online_minutes: 50,
            storage_window_minutes: 60,
            storage_challenge_interval_hours: 4,
            download_timeout_secs: 600,
            faucet_units: UNITS_PER_ARC,
            import_reward_total_units: 10_000_000, // 0.1 ARC
            import_immediate_units: 200_000,       // 0.002 ARC
            import_vesting_periods: 150,
            import_period_online_hours: 4,
            import_period_percent: 3,
            import_audit_initial_percent: 10,
            import_audit_normal_percent: 50,
            import_audit_grace_checks: 3,
            import_fuse_failures: 5,
            import_unlock_downloads: 2,
            download_price_units: UNITS_PER_ARC, // 1 ARC
            download_provider_percent: 50,
            download_random_peer_percent: 15,
            download_random_relay_percent: 5,
            transfer_tax_percent: 10,
            transfer_min_interval_slots: 1,
            transfer_daily_limit_units: 10 * UNITS_PER_ARC,
            transfer_min_account_age_slots: 0,
        }
    }

    /// Target parameters (3 ARC/day) retained for simulation/parameter tests.
    pub fn target_3_arc() -> Self {
        let mut p = Self::testnet();
        p.online_daily_expected_units = 3 * UNITS_PER_ARC;
        p.storage_daily_expected_per_1000mb_units = 3 * UNITS_PER_ARC;
        p
    }

    pub fn price_for_book(&self, _original_size: u64) -> u64 {
        self.download_price_units
    }

    pub fn download_burn_units(&self, price_units: u64) -> u64 {
        let provider = percent_u64(price_units, self.download_provider_percent);
        let peer = percent_u64(price_units, self.download_random_peer_percent);
        let relay = percent_u64(price_units, self.download_random_relay_percent);
        price_units.saturating_sub(provider + peer + relay)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.online_interval_min_secs == 0
            || self.online_interval_max_secs < self.online_interval_min_secs
        {
            return Err("invalid online interval".into());
        }
        if self.online_winners_percent == 0 || self.online_winners_percent > 100 {
            return Err("online_winners_percent must be 1..=100".into());
        }
        if self.download_provider_percent
            + self.download_random_peer_percent
            + self.download_random_relay_percent
            > 100
        {
            return Err("download percentages exceed 100".into());
        }
        if self.storage_atom_units == 0 {
            return Err("storage_atom_units must be non-zero".into());
        }
        if self.import_vesting_periods == 0 || self.import_period_online_hours == 0 {
            return Err("invalid vesting schedule".into());
        }
        if self.import_immediate_units > self.import_reward_total_units {
            return Err("immediate import reward exceeds total".into());
        }
        let burn_per_download = self.download_burn_units(self.download_price_units);
        if (self.import_unlock_downloads as u128) * (burn_per_download as u128)
            <= self.import_reward_total_units as u128
        {
            return Err("unlock burn must exceed the non-catalog import reward".into());
        }
        if !(1..=4).contains(&self.storage_challenge_interval_hours) {
            return Err("storage_challenge_interval_hours must be 1..=4".into());
        }
        if self.download_timeout_secs == 0 {
            return Err("download_timeout_secs must be non-zero".into());
        }
        if self.faucet_units == 0 {
            return Err("faucet_units must be non-zero".into());
        }
        if self.transfer_tax_percent > 100 {
            return Err("transfer_tax_percent must be 0..=100".into());
        }
        Ok(())
    }
}
