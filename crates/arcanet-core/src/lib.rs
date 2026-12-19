//! ArcaNet core primitives: deterministic encryption, adaptive Reed-Solomon
//! erasure coding, canonical manifests and the payment provider interface.

pub mod crypto;
pub mod erasure;
pub mod manifest;
pub mod payment;
pub mod protocol;

pub use erasure::{decode_book, encode_book, Chunk, EncodedBook};
pub use manifest::{
    canonical_shard_size, canonical_stripe_size, chunk_id_of, is_valid_chunk_id, BookMetadata,
    CoreManifest, CryptoInfo, ErasureInfo, ManifestEnvelope, SourceRef, ALG_AES_256_GCM,
    DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, GCM_TAG_LEN, KEY_DERIVATION_V1, MANIFEST_VERSION,
    MAX_SHARD_SIZE, MIN_SHARD_SIZE, NONCE_DERIVATION_V1, PROFILE_CHUNKING_V1, SHARD_ALIGNMENT,
};
pub use payment::{PaymentProvider, ZeroCostPaymentProvider};
pub use protocol::ChunkRequest;

/// Errors produced by `arcanet-core`.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    #[error("manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("encryption failed")]
    Encrypt,
    #[error("decryption failed: authentication error")]
    Decrypt,
    #[error("insufficient shards in stripe {stripe}: have {have}, need {need}")]
    InsufficientShards {
        stripe: usize,
        have: usize,
        need: usize,
    },
    #[error("chunk {chunk_id} failed integrity check")]
    ChunkIntegrity { chunk_id: String },
    #[error("chunk {0} has an unexpected length")]
    ChunkLength(String),
    #[error("erasure coding error: {0}")]
    Erasure(String),
    #[error("decoded size mismatch: expected {expected}, got {actual}")]
    SizeMismatch { expected: u64, actual: usize },
    #[error("book hash mismatch: expected {expected}, got {actual}")]
    BookHashMismatch { expected: String, actual: String },
}

pub type Result<T> = std::result::Result<T, CoreError>;
