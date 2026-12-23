//! Import reward batches: catalog/non-catalog dual track, vesting, audit
//! state machine, slash/burn and fuse.

use serde::{Deserialize, Serialize};

use crate::params::ArcParams;
use crate::units::percent_u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditState {
    Initial,
    Watch,
    Grace { remaining: u32 },
    Normal,
    Terminated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportBatch {
    pub batch_id: String,
    pub importer: String,
    pub book_count: u64,
    /// true: trusted catalog track; false: unlocked non-catalog track.
    pub catalog_track: bool,
    pub remaining_units: u64,
    pub periods_paid: u32,
    /// Number of 4-hour online payout opportunities processed so far,
    /// including retries after a failed 150th tail audit.
    #[serde(default)]
    pub opportunities: u32,
    pub audit_state: AuditState,
    pub consecutive_audit_failures: u32,
    pub start_online_minutes: u64,
    pub paid_units: u64,
    pub burned_units: u64,
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRewardGrant {
    pub batch: ImportBatch,
    pub immediate_units: u64,
}

impl ImportBatch {
    /// Create a batch for a catalog book or an unlocked non-catalog book.
    /// The caller must check catalog membership / demand unlock first.
    pub fn grant(
        batch_id: impl Into<String>,
        importer: impl Into<String>,
        book_count: u64,
        catalog_track: bool,
        start_online_minutes: u64,
        params: &ArcParams,
    ) -> ImportRewardGrant {
        let immediate = params.import_immediate_units.saturating_mul(book_count);
        let total = params.import_reward_total_units.saturating_mul(book_count);
        ImportRewardGrant {
            batch: ImportBatch {
                batch_id: batch_id.into(),
                importer: importer.into(),
                book_count,
                catalog_track,
                remaining_units: total.saturating_sub(immediate),
                periods_paid: 0,
                opportunities: 0,
                audit_state: AuditState::Initial,
                consecutive_audit_failures: 0,
                start_online_minutes,
                paid_units: immediate,
                burned_units: 0,
                completed: book_count == 0 || total == immediate,
            },
            immediate_units: immediate,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VestingOutcome {
    pub paid_units: u64,
    pub burned_units: u64,
    pub audit_checked: bool,
    pub audit_passed: Option<bool>,
    pub completed: bool,
    pub terminated: bool,
}

fn state_check_percent(state: AuditState, params: &ArcParams) -> u64 {
    match state {
        AuditState::Initial => params.import_audit_initial_percent,
        AuditState::Watch | AuditState::Grace { .. } => 100,
        AuditState::Normal => params.import_audit_normal_percent,
        AuditState::Terminated => 0,
    }
}

fn transition_after_pass(state: AuditState, params: &ArcParams) -> AuditState {
    match state {
        AuditState::Initial | AuditState::Watch => AuditState::Grace {
            remaining: params.import_audit_grace_checks,
        },
        AuditState::Grace { remaining } => {
            if remaining <= 1 {
                AuditState::Normal
            } else {
                AuditState::Grace {
                    remaining: remaining - 1,
                }
            }
        }
        AuditState::Normal => AuditState::Normal,
        AuditState::Terminated => AuditState::Terminated,
    }
}

/// Process one 4-hour online payout opportunity for a batch.
///
/// `roll_0_99` is the audit roll (derived from a verifiable seed by the
/// ledger); `audit_passed` is only consulted when the roll selects an audit.
pub fn process_vesting_period(
    batch: &mut ImportBatch,
    params: &ArcParams,
    roll_0_99: u64,
    audit_passed: bool,
) -> VestingOutcome {
    if batch.completed || batch.remaining_units == 0 || batch.audit_state == AuditState::Terminated
    {
        return VestingOutcome {
            completed: true,
            terminated: batch.audit_state == AuditState::Terminated,
            ..Default::default()
        };
    }

    let final_tail = batch.periods_paid >= params.import_vesting_periods;
    let final_attempt =
        final_tail || batch.periods_paid.saturating_add(1) >= params.import_vesting_periods;
    let percent = if final_attempt {
        100
    } else {
        state_check_percent(batch.audit_state, params)
    };
    let audit_checked = (roll_0_99 % 100) < percent;

    if audit_checked && !audit_passed {
        batch.consecutive_audit_failures = batch.consecutive_audit_failures.saturating_add(1);
        if batch.consecutive_audit_failures >= params.import_fuse_failures.max(1) {
            let burned = batch.remaining_units;
            batch.remaining_units = 0;
            batch.burned_units = batch.burned_units.saturating_add(burned);
            batch.audit_state = AuditState::Terminated;
            batch.completed = true;
            return VestingOutcome {
                burned_units: burned,
                audit_checked: true,
                audit_passed: Some(false),
                completed: true,
                terminated: true,
                ..Default::default()
            };
        }

        let mut burned = 0u64;
        if !final_attempt {
            // Slash the scheduled 3% for periods 1..149; before the tail it
            // must never remain in `remaining_units` to be claimed at period 150.
            let scheduled = percent_u64(batch.remaining_units, params.import_period_percent);
            batch.remaining_units = batch.remaining_units.saturating_sub(scheduled);
            batch.burned_units = batch.burned_units.saturating_add(scheduled);
            batch.periods_paid = batch.periods_paid.saturating_add(1);
            burned = scheduled;
        } else if final_tail {
            // Tail was already due; a failed tail check holds the remaining
            // tail for another 100% re-check (fuse still applies).
            batch.periods_paid = batch.periods_paid.saturating_add(1);
        } else {
            // The 150th tail check failed: retain the tail for a 100% re-check
            // instead of slashing it immediately (fuse still applies).
            batch.periods_paid = params.import_vesting_periods;
        }
        batch.audit_state = AuditState::Watch;
        return VestingOutcome {
            burned_units: burned,
            audit_checked: true,
            audit_passed: Some(false),
            completed: false,
            terminated: false,
            ..Default::default()
        };
    }

    let next_period = batch.periods_paid.saturating_add(1);
    let is_final = final_attempt;
    let paid = if is_final {
        batch.remaining_units
    } else {
        percent_u64(batch.remaining_units, params.import_period_percent)
    };
    batch.remaining_units = batch.remaining_units.saturating_sub(paid);
    batch.paid_units = batch.paid_units.saturating_add(paid);
    if !final_tail {
        batch.periods_paid = next_period.min(params.import_vesting_periods);
    }
    let completed = batch.remaining_units == 0;
    if audit_checked {
        batch.consecutive_audit_failures = 0;
        batch.audit_state = transition_after_pass(batch.audit_state, params);
    }
    if completed {
        batch.completed = true;
    }
    VestingOutcome {
        paid_units: paid,
        burned_units: 0,
        audit_checked,
        audit_passed: if audit_checked { Some(true) } else { None },
        completed,
        terminated: false,
    }
}

/// Demand unlock for non-catalog new books.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookDemandTracker {
    pub book_id: String,
    pub importer: String,
    pub buyers: Vec<String>,
    pub unlocked: bool,
}

impl BookDemandTracker {
    pub fn new(book_id: impl Into<String>, importer: impl Into<String>) -> Self {
        Self {
            book_id: book_id.into(),
            importer: importer.into(),
            buyers: Vec::new(),
            unlocked: false,
        }
    }

    /// Record a paid download. Related accounts (same person/IP cluster) do
    /// not count toward the distinct non-associated buyer requirement.
    pub fn record_paid_download(
        &mut self,
        buyer: &str,
        associated: bool,
        params: &ArcParams,
    ) -> bool {
        if self.unlocked {
            return true;
        }
        if associated || buyer == self.importer || self.buyers.iter().any(|b| b == buyer) {
            return false;
        }
        self.buyers.push(buyer.to_string());
        let required = params.import_unlock_downloads.max(1) as usize;
        if self.buyers.len() >= required {
            self.unlocked = true;
        }
        self.unlocked
    }
}
