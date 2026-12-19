use serde::{Deserialize, Serialize};

/// Chunk request packet. The `voucher` field is mandatory even in v0.1
/// where it is always empty (see [`crate::ZeroCostPaymentProvider`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRequest {
    pub chunk_id: String,
    #[serde(with = "serde_bytes")]
    pub voucher: Vec<u8>,
}
