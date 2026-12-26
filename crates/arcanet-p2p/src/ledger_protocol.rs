//! Ledger request/response protocol: `/arcanet/ledger/0.1.0`.
//!
//! Phase 1 exposes testnet registration, heartbeat, faucet and read-only
//! queries. Larger transactions can be added as new enum variants later.

use std::time::Duration;

use arcanet_ledger::{AccountHistoryEntry, BuyerChunkAck, InventoryEntry, SettlementOutcome};
use libp2p::{
    request_response::{self, ProtocolSupport},
    StreamProtocol,
};
use serde::{Deserialize, Serialize};

pub const LEDGER_PROTOCOL: &str = "/arcanet/ledger/0.1.0";

/// Canonical bytes signed by the buyer for a BuyerChunkAck.
pub fn buyer_ack_payload(
    download_id: &str,
    buyer: &str,
    chunk_id: &str,
    provider_id: &str,
    bytes: u64,
) -> Vec<u8> {
    format!("arcanet/buyer-chunk-ack/v1|{download_id}|{buyer}|{chunk_id}|{provider_id}|{bytes}")
        .into_bytes()
}

/// Canonical bytes signed by a relay for a ledger checkpoint.
pub fn checkpoint_payload(network_id: &str, genesis_hash: &str, seq: u64, hash: &str) -> Vec<u8> {
    format!("arcanet/ledger-checkpoint/v1|{network_id}|{genesis_hash}|{seq}|{hash}").into_bytes()
}

/// Canonical bytes signed by a relay for a download payment ticket.
pub fn download_ticket_payload(
    download_id: &str,
    buyer: &str,
    manifest_id: &str,
    relay: &str,
    expires_unix: u64,
) -> Vec<u8> {
    format!(
        "arcanet/download-ticket/v1|{download_id}|{buyer}|{manifest_id}|{relay}|{expires_unix}"
    )
    .into_bytes()
}

/// Canonical bytes signed by a primary relay for a full ledger snapshot.
pub fn snapshot_payload(
    network_id: &str,
    genesis_hash: &str,
    seq: u64,
    checkpoint_hash: &str,
    state_blake3: &str,
) -> Vec<u8> {
    format!(
        "arcanet/ledger-snapshot/v1|{network_id}|{genesis_hash}|{seq}|{checkpoint_hash}|{state_blake3}"
    )
    .into_bytes()
}

/// Relay-signed capability ticket carried in `ChunkRequest.voucher` when the
/// ledger is enabled so storage peers can verify escrow without contacting a relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadTicket {
    pub download_id: String,
    pub buyer: String,
    pub manifest_id: String,
    pub relay: String,
    pub expires_unix: u64,
    #[serde(with = "serde_bytes")]
    pub relay_signature: Vec<u8>,
}

/// Auto-registration payload for a legal book manifest. Chunk sizes are not
/// trusted from the client; the relay derives them from `original_size`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRegistration {
    pub manifest_id: String,
    pub book_id: String,
    #[serde(default)]
    pub md5: String,
    pub original_size: u64,
    pub chunks: Vec<String>,
}

/// Summary of one import reward vesting batch for API/GUI display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportBatchSummary {
    pub batch_id: String,
    pub book_count: u64,
    pub catalog_track: bool,
    pub paid_units: u64,
    pub remaining_units: u64,
    pub burned_units: u64,
    pub periods_paid: u32,
    pub completed: bool,
    pub audit_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LedgerRequest {
    /// Register the requesting libp2p peer identity (peer id is authenticated
    /// by the request-response connection, never trusted from a field).
    Register,
    /// Online heartbeat; relay uses its own clock for the 5-minute slot.
    Heartbeat,
    /// Testnet faucet (fixed amount, one claim per account).
    Faucet,
    QueryAccount,
    /// Public read-only query for another account (e.g. relay balance).
    QueryAccountOf {
        peer: String,
    },
    QueryCheckpoint,
    /// Query per-account balance history (own account unless `peer` is set).
    QueryHistory {
        #[serde(default)]
        peer: Option<String>,
        #[serde(default)]
        limit: u32,
    },
    /// Register legal manifests learned from normal import/upload flows so
    /// storage rewards no longer require a manually exported whitelist file.
    RegisterManifests {
        manifests: Vec<ManifestRegistration>,
    },
    /// Submit the peer's claimed held chunks; relay whitelists them and issues
    /// a random one-chunk storage challenge.
    SubmitInventory {
        entries: Vec<InventoryEntry>,
    },
    /// Streaming compact inventory upload. `data` is a concatenation of raw
    /// 32-byte BLAKE3 chunk digests; the final batch (`done=true`) triggers
    /// verification and a random storage challenge.
    InventoryBatch {
        sync_id: u64,
        seq: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        done: bool,
    },
    /// Answer a storage challenge. Phase 1 sends the full chunk (<=256 KiB);
    /// the optional fields are reserved for phase-2 4 KiB Merkle proofs.
    SubmitStorageProof {
        challenge_id: String,
        chunk_id: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        proof_mode: String,
        #[serde(with = "serde_bytes")]
        subchunk_merkle: Vec<u8>,
    },
    /// Buyer opens a download escrow; relay generates download_id and locks price.
    OpenDownload {
        book_size: u64,
        download_id: String,
        /// Optional canonical book_id for the non-catalogue demand track.
        #[serde(default)]
        book_id: Option<String>,
        /// Optional manifest_id bound into the relay-signed `DownloadTicket`.
        #[serde(default)]
        manifest_id: Option<String>,
    },
    /// Provider submits a buyer-signed chunk acknowledgement.
    SubmitBuyerAck(BuyerChunkAck),
    /// Buyer submits final settlement after all chunks are delivered. The
    /// complete ack set is included so settlement cannot race earlier acks.
    SettleDownload {
        download_id: String,
        #[serde(default)]
        acks: Vec<BuyerChunkAck>,
    },
    /// Timeout settlement when the buyer does not submit final settlement.
    TimeoutDownload {
        download_id: String,
    },
    /// Relay-only testnet ledger reset (new genesis; book Vault untouched).
    ResetTestnet,
    /// Transfer ARC to another registered peer; tax is burned by the relay.
    Transfer {
        to: String,
        amount_units: u64,
    },
    /// Catalogue-track import claim: pairs of (book_id, md5). Only books in
    /// the trusted catalogue and not previously rewarded receive a grant.
    ClaimCatalogImport {
        books: Vec<(String, String)>,
    },
    /// Register a non-catalogue candidate (no immediate reward).
    RegisterNonCatalogBook {
        book_id: String,
    },
    /// Batch form for large imports (e.g. >10k books in one torrent).
    RegisterNonCatalogBooks {
        book_ids: Vec<String>,
    },
    /// Record a paid download for a non-catalogue candidate; may unlock reward.
    DemandDownload {
        book_id: String,
    },
    /// Renew the periodic one-chunk storage challenge using the relay's cached
    /// inventory. This does not rescan or re-upload the peer's inventory.
    RequestStorageChallenge,
    /// Query extended per-account details: verified storage weight/challenge
    /// validity, download price, import vesting batches and demand books.
    QueryDetails {
        #[serde(default)]
        peer: Option<String>,
    },
    /// Mirror relay requests a full signed ledger snapshot from the primary relay.
    SyncSnapshot {
        after_seq: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LedgerResponse {
    Ok {
        message: String,
    },
    Account {
        registered: bool,
        is_relay: bool,
        balance_units: u64,
        online_minutes: u64,
        checkpoint_hash: String,
        /// Whether this account has already claimed the one-time testnet faucet.
        #[serde(default)]
        faucet_claimed: bool,
    },
    Checkpoint {
        network_id: String,
        genesis_hash: String,
        seq: u64,
        hash: String,
        /// Relay PeerId and Ed25519 signature over `checkpoint_payload`.
        #[serde(default)]
        relay: String,
        #[serde(default)]
        relay_signature: Vec<u8>,
    },
    StorageChallenge {
        challenge_id: String,
        chunk_id: String,
        nonce: u64,
        proof_mode: String,
    },
    StorageAccepted {
        weight_bytes: u64,
        valid_until_hour: u64,
    },
    DownloadOpened {
        download_id: String,
        price_units: u64,
        #[serde(default)]
        ticket: Option<DownloadTicket>,
    },
    Settlement(SettlementOutcome),
    ImportGrant {
        granted: bool,
        batch_id: Option<String>,
        book_count: u64,
        immediate_units: u64,
        remaining_units: u64,
    },
    Transferred {
        from: String,
        to: String,
        amount_units: u64,
        net_units: u64,
        tax_burned_units: u64,
        balance_units: u64,
    },
    History {
        peer: String,
        entries: Vec<AccountHistoryEntry>,
    },
    Details {
        peer: String,
        registered: bool,
        balance_units: u64,
        download_price_units: u64,
        storage_weight_bytes: u64,
        storage_chunk_count: usize,
        storage_valid_until_hour: Option<u64>,
        current_hour: u64,
        active_vesting_batches: usize,
        vesting_remaining_units: u64,
        vesting_paid_units: u64,
        import_batches: Vec<ImportBatchSummary>,
        pending_demand_books: usize,
    },
    Snapshot {
        primary_relay: String,
        network_id: String,
        genesis_hash: String,
        seq: u64,
        checkpoint_hash: String,
        #[serde(with = "serde_bytes")]
        state_json: Vec<u8>,
        #[serde(with = "serde_bytes")]
        relay_signature: Vec<u8>,
    },
    Error {
        message: String,
    },
}

pub type LedgerBehaviour = request_response::cbor::Behaviour<LedgerRequest, LedgerResponse>;

pub fn ledger_behaviour() -> LedgerBehaviour {
    let protocols = [(StreamProtocol::new(LEDGER_PROTOCOL), ProtocolSupport::Full)];
    let config = request_response::Config::default().with_request_timeout(Duration::from_secs(15));
    request_response::cbor::Behaviour::new(protocols, config)
}
