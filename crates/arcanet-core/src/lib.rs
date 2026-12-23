//! ArcaNet core primitives: deterministic encryption, adaptive Reed-Solomon
//! erasure coding, canonical manifests and the payment provider interface.

pub mod alias;
pub mod crypto;
pub mod erasure;
pub mod manifest;
pub mod payment;
pub mod protocol;

pub use alias::{
    derive_md5_keys, hex_lower, lookup_key_hex_for_md5, manifest_has_md5, md5_hex, normalize_md5,
    open_manifest_blob, parse_md5, seal_manifest_blob, Md5LookupKeys, SealedManifestBlob,
    MANIFEST_BLOB_MAGIC, MANIFEST_BLOB_NONCE_LEN, MAX_MANIFEST_BLOB_BYTES, MD5_LOOKUP_CONTEXT,
    MD5_MANIFEST_KEY_CONTEXT,
};
pub use erasure::{
    decode_book, encode_book, encode_book_chunks, Chunk, EncodedBook, EncodedBookMeta,
};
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
    #[error("invalid hash alias: {0}")]
    InvalidAlias(String),
    #[error("random source error: {0}")]
    Random(String),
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
    #[error("chunk sink failed: {0}")]
    ChunkSink(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;
