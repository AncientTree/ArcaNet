//! Arca Credit (ARC) phase-0 ledger primitives.
//!
//! This crate intentionally contains only deterministic integer economics,
//! receipts/state machines and simulation tests. It does not touch the
//! book-store or P2P protocols yet.

pub mod catalog;
pub mod download;
pub mod engine;
pub mod ledger;
pub mod lottery;
pub mod params;
pub mod rng;
pub mod storage;
pub mod units;
pub mod vesting;

pub use catalog::CatalogSnapshot;
pub use download::{
    settle_download_success, settle_download_timeout, BuyerChunkAck, DownloadEscrow,
    SettlementOutcome,
};
pub use engine::{
    AccountHistoryEntry, AccountInfo, DownloadState, EventRecord, InventoryBatchAck, LedgerEngine,
    TransferReceipt, VerifiedInventory, ACCOUNT_HISTORY_LIMIT, MAX_INVENTORY_BATCH_CHUNKS,
};
pub use ledger::{Ledger, LedgerError};
pub use lottery::{
    next_online_interval_secs, online_winners_count, plan_online_epoch, plan_storage_epoch,
    scale_by_daily_cap, OnlineEpochPlan, StorageEpochPlan,
};
pub use params::ArcParams;
pub use storage::{
    decode_chunk_id_bytes, encode_chunk_id_hex, verify_storage_weight, InventoryEntry,
    LegalManifest, StorageRegistry,
};
pub use units::{format_arc, percent_u64, UNITS_PER_ARC};
pub use vesting::{
    process_vesting_period, AuditState, BookDemandTracker, ImportBatch, ImportRewardGrant,
    VestingOutcome,
};
