use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

/// Version of the core manifest format. v2 introduces the canonical profile
/// with deterministic encryption and adaptive shard sizes (no v0.2 compat).
pub const MANIFEST_VERSION: u32 = 2;
pub const PROFILE_CHUNKING_V1: &str = "arcanet/chunking/v1";
pub const ALG_AES_256_GCM: &str = "AES-256-GCM";
pub const KEY_DERIVATION_V1: &str = "blake3-derive-key/v1";
pub const NONCE_DERIVATION_V1: &str = "blake3-derive-key/v1";
pub const DEFAULT_DATA_SHARDS: u8 = 2;
pub const DEFAULT_PARITY_SHARDS: u8 = 2;
pub const GCM_TAG_LEN: usize = 16;

/// Adaptive shard sizing bounds for Canonical Profile v1.
pub const MIN_SHARD_SIZE: u32 = 4096;
pub const MAX_SHARD_SIZE: u32 = 262_144;
pub const SHARD_ALIGNMENT: u32 = 4096;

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

/// Canonical shard size for a plaintext of `original_size` bytes.
///
/// ```text
/// ciphertext_len = original_size + 16
/// per_shard = ceil(ciphertext_len / K)
/// shard_size = clamp(round_up(per_shard, 4 KiB), 4 KiB, 256 KiB)
/// ```
///
/// The formula depends only on `original_size`, so every node computes the
/// same geometry for the same content.
pub fn canonical_shard_size(original_size: u64) -> usize {
    let ciphertext_len = original_size.saturating_add(GCM_TAG_LEN as u64);
    let per_shard = ciphertext_len.div_ceil(DEFAULT_DATA_SHARDS as u64);
    let align = SHARD_ALIGNMENT as u64;
    let aligned = per_shard.div_ceil(align).saturating_mul(align);
    aligned.clamp(MIN_SHARD_SIZE as u64, MAX_SHARD_SIZE as u64) as usize
}

/// Canonical stripe size: `K * shard_size`.
pub fn canonical_stripe_size(original_size: u64) -> usize {
    canonical_shard_size(original_size) * DEFAULT_DATA_SHARDS as usize
}

/// Immutable, content-addressed core manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreManifest {
    pub version: u32,
    pub profile: String,
    pub book_id: String,
    pub original_size: u64,
    pub crypto: CryptoInfo,
    pub erasure: ErasureInfo,
    pub stripes: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoInfo {
    pub alg: String,
    pub key_derivation: String,
    pub nonce_derivation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErasureInfo {
    pub stripe_size: u32,
    pub data_shards: u8,
    pub parity_shards: u8,
}

/// Source provenance (e.g. an Anna's Archive upload_files record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aacid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filepath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesize: Option<u64>,
}

/// Mutable bibliographic metadata stored beside the core manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookMetadata {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional DuXiu book identifier (SS号), extracted from import metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duxiu_ssid: Option<String>,
    /// Detected real file format / extension (e.g. "pdf", "epub", "txt").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Original upload filename (basename including extension). Primary
    /// user-facing name; title/author are secondary metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceRef>,
}

/// User-facing manifest file: immutable core + its content hash + metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEnvelope {
    pub manifest_id: String,
    pub core: CoreManifest,
    #[serde(default)]
    pub metadata: BookMetadata,
}

impl CoreManifest {
    pub fn validate(&self) -> Result<()> {
        if self.version != MANIFEST_VERSION {
            return Err(CoreError::InvalidManifest(format!(
                "unsupported version {}",
                self.version
            )));
        }
        if self.profile != PROFILE_CHUNKING_V1 {
            return Err(CoreError::InvalidManifest(format!(
                "unsupported profile {}",
                self.profile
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
        if self.crypto.key_derivation != KEY_DERIVATION_V1
            || self.crypto.nonce_derivation != NONCE_DERIVATION_V1
        {
            return Err(CoreError::InvalidManifest(
                "unsupported key/nonce derivation".into(),
            ));
        }

        let k = self.erasure.data_shards as usize;
        let m = self.erasure.parity_shards as usize;
        if k != DEFAULT_DATA_SHARDS as usize || m != DEFAULT_PARITY_SHARDS as usize {
            return Err(CoreError::InvalidManifest(format!(
                "profile v1 requires K={DEFAULT_DATA_SHARDS}, M={DEFAULT_PARITY_SHARDS}, got K={k}, M={m}"
            )));
        }
        let expected_stripe_size = canonical_stripe_size(self.original_size) as u32;
        if self.erasure.stripe_size != expected_stripe_size {
            return Err(CoreError::InvalidManifest(format!(
                "stripe_size {} does not match canonical value {expected_stripe_size}",
                self.erasure.stripe_size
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

    /// Deterministic compact JSON bytes used for `manifest_id` hashing.
    pub fn canonical_json(&self) -> Result<String> {
        self.validate()?;
        Ok(serde_json::to_string(self)?)
    }

    /// `manifest_id = BLAKE3(canonical core manifest bytes)`.
    pub fn manifest_id(&self) -> Result<String> {
        let bytes = self.canonical_json()?;
        Ok(blake3::hash(bytes.as_bytes()).to_hex().to_string())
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

impl ManifestEnvelope {
    pub fn new(core: CoreManifest, metadata: BookMetadata) -> Result<Self> {
        core.validate()?;
        let manifest_id = core.manifest_id()?;
        Ok(Self {
            manifest_id,
            core,
            metadata,
        })
    }

    pub fn to_json(&self) -> Result<String> {
        self.core.validate()?;
        if self.core.manifest_id()? != self.manifest_id {
            return Err(CoreError::InvalidManifest(
                "manifest_id does not match core".into(),
            ));
        }
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let envelope: ManifestEnvelope = serde_json::from_str(json)?;
        envelope.core.validate()?;
        if envelope.core.manifest_id()? != envelope.manifest_id {
            return Err(CoreError::InvalidManifest(
                "manifest_id does not match core".into(),
            ));
        }
        Ok(envelope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> CoreManifest {
        // original_size 100 => ciphertext 116 => shard_size 4096 => stripe 8192
        CoreManifest {
            version: MANIFEST_VERSION,
            profile: PROFILE_CHUNKING_V1.into(),
            book_id: "a".repeat(64),
            original_size: 100,
            crypto: CryptoInfo {
                alg: ALG_AES_256_GCM.into(),
                key_derivation: KEY_DERIVATION_V1.into(),
                nonce_derivation: NONCE_DERIVATION_V1.into(),
            },
            erasure: ErasureInfo {
                stripe_size: 8192,
                data_shards: DEFAULT_DATA_SHARDS,
                parity_shards: DEFAULT_PARITY_SHARDS,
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
    fn adaptive_shard_size_matches_table() {
        // 10 KiB -> 8 KiB
        assert_eq!(canonical_shard_size(10 * 1024), 8192);
        // 100 KiB -> 52 KiB
        assert_eq!(canonical_shard_size(100 * 1024), 52 * 1024);
        // large files cap at 256 KiB
        assert_eq!(canonical_shard_size(7_519_650), 262_144);
        assert_eq!(canonical_shard_size(0), 4096);
        assert_eq!(canonical_stripe_size(7_519_650), 524_288);
    }

    #[test]
    fn json_field_names_match_profile_v1() {
        let env = ManifestEnvelope::new(
            sample_manifest(),
            BookMetadata {
                title: "Test".into(),
                author: "Author".into(),
                md5: Some("0".repeat(32)),
                sha256: None,
                duxiu_ssid: Some("12345678".into()),
                format: Some("pdf".into()),
                original_filename: Some("Test.pdf".into()),
                sources: vec![],
            },
        )
        .unwrap();
        let json = env.to_json().unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        for field in ["manifest_id", "core", "metadata"] {
            assert!(value.get(field).is_some(), "missing field {field}");
        }
        assert_eq!(value["core"]["version"], 2);
        assert_eq!(value["core"]["profile"], "arcanet/chunking/v1");
        assert_eq!(value["core"]["crypto"]["alg"], "AES-256-GCM");
        assert_eq!(
            value["core"]["crypto"]["key_derivation"],
            "blake3-derive-key/v1"
        );
        assert!(value["core"]["crypto"].get("key_b64").is_none());
        assert_eq!(value["core"]["erasure"]["stripe_size"], 8192);
        assert_eq!(value["metadata"]["title"], "Test");
        assert_eq!(value["metadata"]["duxiu_ssid"], "12345678");
        assert_eq!(ManifestEnvelope::from_json(&json).unwrap(), env);
    }

    #[test]
    fn old_manifest_without_duxiu_ssid_still_parses() {
        let env = ManifestEnvelope::new(
            sample_manifest(),
            BookMetadata {
                title: "Legacy".into(),
                author: "".into(),
                md5: None,
                sha256: None,
                duxiu_ssid: None,
                format: None,
                original_filename: None,
                sources: vec![],
            },
        )
        .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&env.to_json().unwrap()).unwrap();
        value["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("duxiu_ssid");
        let json = serde_json::to_string(&value).unwrap();
        let parsed = ManifestEnvelope::from_json(&json).unwrap();
        assert_eq!(parsed.metadata.duxiu_ssid, None);
    }

    #[test]
    fn manifest_id_changes_with_core_not_metadata() {
        let core = sample_manifest();
        let id1 = core.manifest_id().unwrap();
        let env_a = ManifestEnvelope::new(
            core.clone(),
            BookMetadata {
                title: "A".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let env_b = ManifestEnvelope::new(
            core,
            BookMetadata {
                title: "B".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(env_a.manifest_id, id1);
        assert_eq!(env_a.manifest_id, env_b.manifest_id);
    }

    #[test]
    fn rejects_bad_version_profile_and_crypto() {
        let mut m = sample_manifest();
        m.version = 1;
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.profile = "arcanet/chunking/v0".into();
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.crypto.alg = "ChaCha20".into();
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.crypto.key_derivation = "random".into();
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_non_canonical_erasure_or_stripes() {
        let mut m = sample_manifest();
        m.erasure.stripe_size = 1_048_576;
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.erasure.data_shards = 4;
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.stripes[0][0] = "A".repeat(64);
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.stripes[0].push("5".repeat(64));
        assert!(m.validate().is_err());

        let mut m = sample_manifest();
        m.original_size = 100_000; // needs more stripes and different shard size
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_tampered_manifest_id() {
        let mut env = ManifestEnvelope::new(sample_manifest(), BookMetadata::default()).unwrap();
        env.manifest_id = "0".repeat(64);
        let json = serde_json::to_string(&env).unwrap();
        assert!(ManifestEnvelope::from_json(&json).is_err());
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
