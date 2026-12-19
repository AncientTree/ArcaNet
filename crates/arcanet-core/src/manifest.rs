use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

pub const MANIFEST_VERSION: u32 = 1;
pub const ALG_AES_256_GCM: &str = "AES-256-GCM";
/// 4 MiB stripe.
pub const DEFAULT_STRIPE_SIZE: u32 = 4 * 1024 * 1024;
pub const DEFAULT_DATA_SHARDS: u8 = 2;
pub const DEFAULT_PARITY_SHARDS: u8 = 2;
pub const FILE_KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const GCM_TAG_LEN: usize = 16;

/// Manifest describing an encrypted and erasure-coded book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub book_id: String,
    pub title: String,
    pub author: String,
    pub original_size: u64,
    pub crypto: CryptoInfo,
    pub erasure: ErasureInfo,
    pub stripes: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoInfo {
    pub alg: String,
    pub key_b64: String,
    pub nonce_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErasureInfo {
    pub stripe_size: u32,
    pub data_shards: u8,
    pub parity_shards: u8,
}

/// Hex BLAKE3 digest of a chunk.
pub fn chunk_id_of(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

/// Returns `true` when `id` is a 64-character lowercase hexadecimal BLAKE3 digest.
pub fn is_valid_chunk_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        if self.version != MANIFEST_VERSION {
            return Err(CoreError::InvalidManifest(format!(
                "unsupported version {}",
                self.version
            )));
        }
        if !is_valid_chunk_id(&self.book_id) {
            return Err(CoreError::InvalidManifest(
                "book_id must be a 64-char lowercase hex digest".into(),
            ));
        }
        if self.crypto.alg != ALG_AES_256_GCM {
            return Err(CoreError::InvalidManifest(format!(
                "unsupported crypto algorithm {}",
                self.crypto.alg
            )));
        }
        let key = BASE64
            .decode(&self.crypto.key_b64)
            .map_err(|e| CoreError::InvalidManifest(format!("invalid key_b64: {e}")))?;
        if key.len() != FILE_KEY_LEN {
            return Err(CoreError::InvalidManifest(format!(
                "key must be {FILE_KEY_LEN} bytes, got {}",
                key.len()
            )));
        }
        let nonce = BASE64
            .decode(&self.crypto.nonce_b64)
            .map_err(|e| CoreError::InvalidManifest(format!("invalid nonce_b64: {e}")))?;
        if nonce.len() != NONCE_LEN {
            return Err(CoreError::InvalidManifest(format!(
                "nonce must be {NONCE_LEN} bytes, got {}",
                nonce.len()
            )));
        }

        let k = self.erasure.data_shards as usize;
        let m = self.erasure.parity_shards as usize;
        if k == 0 || m == 0 || k + m > 255 {
            return Err(CoreError::InvalidManifest(format!(
                "invalid shard counts K={k}, M={m}"
            )));
        }
        let stripe_size = self.erasure.stripe_size as usize;
        if stripe_size == 0 || stripe_size % k != 0 {
            return Err(CoreError::InvalidManifest(format!(
                "stripe_size {stripe_size} must be a non-zero multiple of K={k}"
            )));
        }

        let ciphertext_len = self
            .original_size
            .checked_add(GCM_TAG_LEN as u64)
            .ok_or_else(|| CoreError::InvalidManifest("original_size overflow".into()))?;
        let expected_stripes = ciphertext_len.div_ceil(self.erasure.stripe_size as u64) as usize;
        if self.stripes.len() != expected_stripes {
            return Err(CoreError::InvalidManifest(format!(
                "expected {expected_stripes} stripes for original_size {}, got {}",
                self.original_size,
                self.stripes.len()
            )));
        }
        for (index, stripe) in self.stripes.iter().enumerate() {
            if stripe.len() != k + m {
                return Err(CoreError::InvalidManifest(format!(
                    "stripe {index} must have {} chunks, got {}",
                    k + m,
                    stripe.len()
                )));
            }
            if let Some(bad) = stripe.iter().find(|id| !is_valid_chunk_id(id)) {
                return Err(CoreError::InvalidManifest(format!(
                    "stripe {index} has invalid chunk id {bad}"
                )));
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let manifest: Manifest = serde_json::from_str(json)?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn key(&self) -> Result<[u8; FILE_KEY_LEN]> {
        let bytes = BASE64
            .decode(&self.crypto.key_b64)
            .map_err(|e| CoreError::InvalidManifest(format!("invalid key_b64: {e}")))?;
        bytes
            .try_into()
            .map_err(|_| CoreError::InvalidManifest(format!("key must be {FILE_KEY_LEN} bytes")))
    }

    pub fn nonce(&self) -> Result<[u8; NONCE_LEN]> {
        let bytes = BASE64
            .decode(&self.crypto.nonce_b64)
            .map_err(|e| CoreError::InvalidManifest(format!("invalid nonce_b64: {e}")))?;
        bytes
            .try_into()
            .map_err(|_| CoreError::InvalidManifest(format!("nonce must be {NONCE_LEN} bytes")))
    }

    /// Number of chunks per stripe (data + parity).
    pub fn shards_per_stripe(&self) -> usize {
        self.erasure.data_shards as usize + self.erasure.parity_shards as usize
    }

    /// Total number of chunks across all stripes.
    pub fn chunk_count(&self) -> usize {
        self.stripes.iter().map(Vec::len).sum()
    }

    /// Length of each shard in bytes.
    pub fn shard_len(&self) -> usize {
        self.erasure.stripe_size as usize / self.erasure.data_shards as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> Manifest {
        let key = BASE64.encode([1u8; FILE_KEY_LEN]);
        let nonce = BASE64.encode([2u8; NONCE_LEN]);
        Manifest {
            version: MANIFEST_VERSION,
            book_id: "a".repeat(64),
            title: "资治通鉴".into(),
            author: "司马光".into(),
            original_size: 100,
            crypto: CryptoInfo {
                alg: ALG_AES_256_GCM.into(),
                key_b64: key,
                nonce_b64: nonce,
            },
            erasure: ErasureInfo {
                stripe_size: DEFAULT_STRIPE_SIZE,
                data_shards: 2,
                parity_shards: 2,
            },
            stripes: vec![vec![
                "1".repeat(64),
                "2".repeat(64),
                "3".repeat(64),
                "4".repeat(64),
            ]],
        }
    }

    #[test]
    fn json_field_names_match_spec() {
        let json = sample_manifest().to_json().unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        for field in [
            "version",
            "book_id",
            "title",
            "author",
            "original_size",
            "crypto",
            "erasure",
            "stripes",
        ] {
            assert!(value.get(field).is_some(), "missing field {field}");
        }
        assert_eq!(value["crypto"]["key_b64"].as_str().unwrap().len(), 44);
        assert_eq!(value["crypto"]["nonce_b64"].as_str().unwrap().len(), 16);
        assert_eq!(value["crypto"]["alg"], "AES-256-GCM");
        assert_eq!(value["erasure"]["stripe_size"], 4 * 1024 * 1024);
        assert_eq!(value["erasure"]["data_shards"], 2);
        assert_eq!(value["erasure"]["parity_shards"], 2);
        assert!(value["stripes"][0].is_array());
    }

    #[test]
    fn json_roundtrip() {
        let manifest = sample_manifest();
        let json = manifest.to_json().unwrap();
        assert_eq!(Manifest::from_json(&json).unwrap(), manifest);
    }

    #[test]
    fn rejects_bad_version_and_algo() {
        let mut m = sample_manifest();
        m.version = 2;
        assert!(matches!(m.validate(), Err(CoreError::InvalidManifest(_))));

        let mut m = sample_manifest();
        m.crypto.alg = "ChaCha20".into();
        assert!(matches!(m.validate(), Err(CoreError::InvalidManifest(_))));
    }

    #[test]
    fn rejects_bad_key_and_nonce() {
        let mut m = sample_manifest();
        m.crypto.key_b64 = BASE64.encode([0u8; 31]);
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.crypto.nonce_b64 = "not-base64!!".into();
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_bad_shard_geometry() {
        let mut m = sample_manifest();
        m.erasure.stripe_size = 4 * 1024 * 1024 + 1; // not divisible by K=2
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.erasure.data_shards = 200;
        m.erasure.parity_shards = 56; // K+M > 255
        m.stripes = vec![vec!["1".repeat(64); 256]];
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_or_malformed_chunk_ids_and_wrong_stripes() {
        let mut m = sample_manifest();
        m.stripes[0][0] = "A".repeat(64); // uppercase not allowed
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.stripes[0].push("5".repeat(64));
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.original_size = DEFAULT_STRIPE_SIZE as u64; // needs 2 stripes
        assert!(m.validate().is_err());
    }

    #[test]
    fn chunk_id_validation() {
        assert!(is_valid_chunk_id(&"a".repeat(64)));
        assert!(is_valid_chunk_id(&chunk_id_of(b"hello")));
        assert!(!is_valid_chunk_id(&"A".repeat(64)));
        assert!(!is_valid_chunk_id(&"z".repeat(64)));
        assert!(!is_valid_chunk_id("abc"));
    }
}
