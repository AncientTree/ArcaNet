//! Minimal integer ledger core for phase-0 conservation tests.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

use crate::download::SettlementOutcome;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    InsufficientBalance(String),
    EscrowNotFound(String),
    Overflow,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientBalance(account) => write!(f, "insufficient balance: {account}"),
            Self::EscrowNotFound(id) => write!(f, "escrow not found: {id}"),
            Self::Overflow => write!(f, "ledger arithmetic overflow"),
        }
    }
}

impl std::error::Error for LedgerError {}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Ledger {
    balances: BTreeMap<String, u64>,
    escrow: BTreeMap<String, u64>,
    minted: u64,
    burned: u64,
}

impl Ledger {
    pub fn balance(&self, account: &str) -> u64 {
        self.balances.get(account).copied().unwrap_or(0)
    }

    pub fn escrow_balance(&self, escrow_id: &str) -> u64 {
        self.escrow.get(escrow_id).copied().unwrap_or(0)
    }

    pub fn minted(&self) -> u64 {
        self.minted
    }

    pub fn burned(&self) -> u64 {
        self.burned
    }

    pub fn total_balance(&self) -> u64 {
        self.balances.values().sum()
    }

    pub fn total_escrow(&self) -> u64 {
        self.escrow.values().sum()
    }

    pub fn mint(&mut self, account: &str, amount: u64) -> Result<(), LedgerError> {
        self.minted = self
            .minted
            .checked_add(amount)
            .ok_or(LedgerError::Overflow)?;
        let entry = self.balances.entry(account.to_string()).or_insert(0);
        *entry = entry.checked_add(amount).ok_or(LedgerError::Overflow)?;
        Ok(())
    }

    pub fn credit(&mut self, account: &str, amount: u64) -> Result<(), LedgerError> {
        let entry = self.balances.entry(account.to_string()).or_insert(0);
        *entry = entry.checked_add(amount).ok_or(LedgerError::Overflow)?;
        Ok(())
    }

    pub fn burn(&mut self, account: &str, amount: u64) -> Result<(), LedgerError> {
        let current = self.balance(account);
        if current < amount {
            return Err(LedgerError::InsufficientBalance(account.to_string()));
        }
        self.balances.insert(account.to_string(), current - amount);
        self.burned = self
            .burned
            .checked_add(amount)
            .ok_or(LedgerError::Overflow)?;
        Ok(())
    }

    pub fn transfer(&mut self, from: &str, to: &str, amount: u64) -> Result<(), LedgerError> {
        let current = self.balance(from);
        if current < amount {
            return Err(LedgerError::InsufficientBalance(from.to_string()));
        }
        self.balances.insert(from.to_string(), current - amount);
        self.credit(to, amount)
    }

    /// Atomically debit `net + burn` from `from`, credit `net` to `to`, and
    /// burn the tax portion. Conservation holds even when the tax is non-zero.
    pub fn transfer_with_burn(
        &mut self,
        from: &str,
        to: &str,
        net: u64,
        burn: u64,
    ) -> Result<(), LedgerError> {
        let total = net.checked_add(burn).ok_or(LedgerError::Overflow)?;
        let current = self.balance(from);
        if current < total {
            return Err(LedgerError::InsufficientBalance(from.to_string()));
        }
        let burned = self.burned.checked_add(burn).ok_or(LedgerError::Overflow)?;
        self.balances.insert(from.to_string(), current - total);
        self.credit(to, net)?;
        self.burned = burned;
        Ok(())
    }

    pub fn open_escrow(
        &mut self,
        escrow_id: &str,
        buyer: &str,
        amount: u64,
    ) -> Result<(), LedgerError> {
        let current = self.balance(buyer);
        if current < amount {
            return Err(LedgerError::InsufficientBalance(buyer.to_string()));
        }
        self.balances.insert(buyer.to_string(), current - amount);
        self.escrow.insert(escrow_id.to_string(), amount);
        Ok(())
    }

    /// Apply a download/timeout settlement and return total burned.
    pub fn apply_settlement(
        &mut self,
        escrow_id: &str,
        buyer: &str,
        outcome: &SettlementOutcome,
    ) -> Result<u64, LedgerError> {
        let amount = self
            .escrow
            .remove(escrow_id)
            .ok_or_else(|| LedgerError::EscrowNotFound(escrow_id.to_string()))?;
        if outcome.total_units() != amount {
            return Err(LedgerError::Overflow);
        }
        for (provider, units) in &outcome.provider_payouts {
            self.credit(provider, *units)?;
        }
        if let Some((peer, units)) = &outcome.random_peer {
            self.credit(peer, *units)?;
        }
        if let Some((relay, units)) = &outcome.random_relay {
            self.credit(relay, *units)?;
        }
        if outcome.refund_units > 0 {
            self.credit(buyer, outcome.refund_units)?;
        }
        if outcome.burned_units > 0 {
            self.burned = self
                .burned
                .checked_add(outcome.burned_units)
                .ok_or(LedgerError::Overflow)?;
        }
        Ok(outcome.burned_units)
    }

    /// Conservation invariant: minted = balances + escrow + burned.
    pub fn is_conserved(&self) -> bool {
        self.minted as u128
            == self.total_balance() as u128 + self.total_escrow() as u128 + self.burned as u128
    }
}
