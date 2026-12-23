//! Local chunk store (`Vault`) for ArcaNet.
//!
//! Chunks are content-addressed and stored under two-character hash buckets:
//! `<root>/<chunk_id[..2]>/<chunk_id>`. Only encrypted shards are stored here;
//! original file names and decryption keys never touch the vault.

pub mod vault;

pub use vault::{inspect_vault_readonly, Vault, VaultInspect, DEFAULT_QUOTA_BYTES};

/// Errors produced by `arcanet-storage`.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid chunk id: {0}")]
    InvalidChunkId(String),
    #[error("chunk hash mismatch for {0}")]
    HashMismatch(String),
    #[error("chunk {chunk_id} ({size} bytes) exceeds quota ({quota} bytes)")]
    ExceedsQuota {
        chunk_id: String,
        size: u64,
        quota: u64,
    },
    #[error("vault metadata error: {0}")]
    Meta(#[from] serde_json::Error),
    #[error("vault lock poisoned")]
    LockPoisoned,
}

pub type Result<T> = std::result::Result<T, StorageError>;
