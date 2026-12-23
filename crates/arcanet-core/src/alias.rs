//! File-hash aliases for capability-addressed lookup.
//!
//! External catalogs (Swarmholler, Anna's Archive, LibGen, ...) identify an
//! exact file by its MD5.  ArcaNet derives two deterministic values from that
//! MD5 entirely offline:
//!
//! * `lookup_key`   — Kademlia provider key (32 bytes, hex-encoded on the wire)
//! * `manifest_key` — AES-256-GCM key for the encrypted manifest blob
//!
//! The blob format is `b"AMF1" || nonce[12] || AES-256-GCM(json, key, nonce)`.
//! A fresh random nonce is used for every seal so mutable metadata updates do
//! not reuse a GCM nonce.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use md5::Digest as _;

use crate::{BookMetadata, CoreError, ManifestEnvelope, Result};

pub const MANIFEST_BLOB_MAGIC: &[u8; 4] = b"AMF1";
pub const MANIFEST_BLOB_NONCE_LEN: usize = 12;
pub const MAX_MANIFEST_BLOB_BYTES: usize = 8 * 1024 * 1024;
pub const MD5_LOOKUP_CONTEXT: &str = "arcanet/md5-lookup/v1";
pub const MD5_MANIFEST_KEY_CONTEXT: &str = "arcanet/md5-manifest-key/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Md5LookupKeys {
    pub lookup_key: [u8; 32],
    pub manifest_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedManifestBlob {
    pub md5: String,
    /// Lowercase hex of `Md5LookupKeys::lookup_key`.
    pub lookup_key: String,
    pub blob: Vec<u8>,
}

/// Normalize a 32-hex-digit MD5 (optional `md5:` prefix, any case) to 16 bytes.
pub fn parse_md5(input: &str) -> Result<[u8; 16]> {
    let value = input.trim();
    let value = value
        .strip_prefix("md5:")
        .or_else(|| value.strip_prefix("MD5:"))
        .unwrap_or(value)
        .trim();
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CoreError::InvalidAlias(format!(
            "MD5 必须是 32 位十六进制: {input:?}"
        )));
    }
    let mut out = [0u8; 16];
    for (i, chunk) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (chunk[0] as char)
            .to_digit(16)
            .ok_or_else(|| CoreError::InvalidAlias(input.to_string()))? as u8;
        let lo = (chunk[1] as char)
            .to_digit(16)
            .ok_or_else(|| CoreError::InvalidAlias(input.to_string()))? as u8;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

/// Lowercase 32-hex MD5 string.
pub fn normalize_md5(input: &str) -> Result<String> {
    let raw = parse_md5(input)?;
    Ok(hex_lower(&raw))
}

/// Derive the provider lookup key and manifest encryption key from MD5 bytes.
pub fn derive_md5_keys(md5: &[u8; 16]) -> Md5LookupKeys {
    Md5LookupKeys {
        lookup_key: blake3::derive_key(MD5_LOOKUP_CONTEXT, md5),
        manifest_key: blake3::derive_key(MD5_MANIFEST_KEY_CONTEXT, md5),
    }
}

/// Lowercase hex encoding for small byte slices (keys/digests).
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// MD5 hex digest of `data` (used to verify restored files against aliases).
pub fn md5_hex(data: &[u8]) -> String {
    hex_lower(&md5::Md5::digest(data))
}

/// Lookup key (hex) derived from an MD5 alias.
pub fn lookup_key_hex_for_md5(md5: &str) -> Result<String> {
    let raw = parse_md5(md5)?;
    Ok(hex_lower(&derive_md5_keys(&raw).lookup_key))
}

/// Encrypt a manifest envelope into an `AMF1` blob for its `metadata.md5`.
pub fn seal_manifest_blob(envelope: &ManifestEnvelope) -> Result<SealedManifestBlob> {
    let md5 = envelope
        .metadata
        .md5
        .as_deref()
        .ok_or_else(|| CoreError::InvalidAlias("manifest 缺少 metadata.md5".into()))?;
    let normalized_md5 = normalize_md5(md5)?;
    let raw_md5 = parse_md5(&normalized_md5)?;
    let keys = derive_md5_keys(&raw_md5);

    // Validate manifest_id/core before encrypting.
    let json = envelope.to_json()?;
    let mut nonce = [0u8; MANIFEST_BLOB_NONCE_LEN];
    getrandom::getrandom(&mut nonce)
        .map_err(|e| CoreError::Random(format!("生成 manifest nonce 失败: {e}")))?;
    let cipher = Aes256Gcm::new_from_slice(&keys.manifest_key).map_err(|_| CoreError::Encrypt)?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), json.as_bytes())
        .map_err(|_| CoreError::Encrypt)?;

    let mut blob =
        Vec::with_capacity(MANIFEST_BLOB_MAGIC.len() + MANIFEST_BLOB_NONCE_LEN + ciphertext.len());
    blob.extend_from_slice(MANIFEST_BLOB_MAGIC);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&ciphertext);
    if blob.len() > MAX_MANIFEST_BLOB_BYTES {
        return Err(CoreError::InvalidAlias(format!(
            "加密 Manifest 过大: {} 字节（上限 {}）",
            blob.len(),
            MAX_MANIFEST_BLOB_BYTES
        )));
    }
    Ok(SealedManifestBlob {
        md5: normalized_md5,
        lookup_key: hex_lower(&keys.lookup_key),
        blob,
    })
}

/// Decrypt and validate an `AMF1` manifest blob against the requested MD5.
pub fn open_manifest_blob(md5: &str, blob: &[u8]) -> Result<ManifestEnvelope> {
    if blob.len() > MAX_MANIFEST_BLOB_BYTES {
        return Err(CoreError::InvalidAlias(format!(
            "Manifest blob 过大: {} 字节",
            blob.len()
        )));
    }
    let header_len = MANIFEST_BLOB_MAGIC.len() + MANIFEST_BLOB_NONCE_LEN;
    if blob.len() < header_len + crate::GCM_TAG_LEN || &blob[..4] != MANIFEST_BLOB_MAGIC {
        return Err(CoreError::InvalidAlias(
            "Manifest blob 格式或魔数无效".into(),
        ));
    }
    let normalized_md5 = normalize_md5(md5)?;
    let raw_md5 = parse_md5(&normalized_md5)?;
    let keys = derive_md5_keys(&raw_md5);
    let nonce_slice = &blob[4..header_len];
    let ciphertext = &blob[header_len..];
    let cipher = Aes256Gcm::new_from_slice(&keys.manifest_key).map_err(|_| CoreError::Decrypt)?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(nonce_slice), ciphertext)
        .map_err(|_| CoreError::Decrypt)?;
    let json = String::from_utf8(plaintext)
        .map_err(|e| CoreError::InvalidAlias(format!("Manifest 不是 UTF-8: {e}")))?;
    let envelope = ManifestEnvelope::from_json(&json)?;
    let actual_md5 = envelope
        .metadata
        .md5
        .as_deref()
        .and_then(|m| normalize_md5(m).ok())
        .ok_or_else(|| CoreError::InvalidAlias("Manifest 缺少有效 metadata.md5".into()))?;
    if actual_md5 != normalized_md5 {
        return Err(CoreError::InvalidAlias(format!(
            "Manifest md5 不匹配: 请求 {}，实际 {}",
            normalized_md5, actual_md5
        )));
    }
    Ok(envelope)
}

/// Convenience for tests / callers that want a manifest metadata with md5 set.
pub fn manifest_has_md5(metadata: &BookMetadata) -> bool {
    metadata
        .md5
        .as_deref()
        .and_then(|m| parse_md5(m).ok())
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        canonical_stripe_size, CoreManifest, CryptoInfo, ErasureInfo, ALG_AES_256_GCM,
        DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, KEY_DERIVATION_V1, MANIFEST_VERSION,
        NONCE_DERIVATION_V1, PROFILE_CHUNKING_V1,
    };

    fn envelope(md5: &str) -> ManifestEnvelope {
        let original_size = 100u64;
        let core = CoreManifest {
            version: MANIFEST_VERSION,
            profile: PROFILE_CHUNKING_V1.into(),
            book_id: "a".repeat(64),
            original_size,
            crypto: CryptoInfo {
                alg: ALG_AES_256_GCM.into(),
                key_derivation: KEY_DERIVATION_V1.into(),
                nonce_derivation: NONCE_DERIVATION_V1.into(),
            },
            erasure: ErasureInfo {
                stripe_size: canonical_stripe_size(original_size) as u32,
                data_shards: DEFAULT_DATA_SHARDS,
                parity_shards: DEFAULT_PARITY_SHARDS,
            },
            stripes: vec![vec![
                "1".repeat(64),
                "2".repeat(64),
                "3".repeat(64),
                "4".repeat(64),
            ]],
        };
        ManifestEnvelope::new(
            core,
            BookMetadata {
                title: "Test".into(),
                author: "Author".into(),
                md5: Some(md5.into()),
                sha256: None,
                duxiu_ssid: None,
                format: None,
                original_filename: None,
                sources: vec![],
            },
        )
        .unwrap()
    }

    #[test]
    fn md5_normalization_and_key_derivation() {
        let lower = "0123456789abcdef0123456789abcdef";
        let upper = "0123456789ABCDEF0123456789ABCDEF";
        assert_eq!(normalize_md5(lower).unwrap(), lower);
        assert_eq!(normalize_md5(upper).unwrap(), lower);
        assert_eq!(normalize_md5(&format!("md5:{upper}")).unwrap(), lower);
        assert!(parse_md5("xyz").is_err());
        assert!(parse_md5(&"g".repeat(32)).is_err());
        assert_eq!(
            lookup_key_hex_for_md5(lower).unwrap(),
            lookup_key_hex_for_md5(upper).unwrap()
        );
        let raw = parse_md5(lower).unwrap();
        let other = parse_md5(&"f".repeat(32)).unwrap();
        let keys = derive_md5_keys(&raw);
        assert_ne!(keys.lookup_key, derive_md5_keys(&other).lookup_key);
        assert_ne!(keys.manifest_key, derive_md5_keys(&other).manifest_key);
        assert_ne!(keys.lookup_key, keys.manifest_key);
    }

    #[test]
    fn blob_roundtrip_and_validation() {
        let md5 = "0123456789abcdef0123456789abcdef";
        let env = envelope(&md5.to_uppercase());
        let sealed = seal_manifest_blob(&env).unwrap();
        assert_eq!(sealed.md5, md5);
        assert_eq!(sealed.lookup_key, lookup_key_hex_for_md5(md5).unwrap());
        assert_eq!(&sealed.blob[..4], MANIFEST_BLOB_MAGIC);
        let opened = open_manifest_blob(md5, &sealed.blob).unwrap();
        assert_eq!(opened.core, env.core);
        assert_eq!(opened.metadata.title, "Test");
        // A different requested MD5 must not decrypt/validate.
        let other = "f".repeat(32);
        assert!(open_manifest_blob(&other, &sealed.blob).is_err());
        // A different nonce/seal produces a different ciphertext.
        let sealed2 = seal_manifest_blob(&env).unwrap();
        assert_ne!(sealed.blob, sealed2.blob);
        assert_eq!(
            open_manifest_blob(md5, &sealed2.blob).unwrap().core,
            env.core
        );
    }

    #[test]
    fn blob_tamper_and_bad_magic_rejected() {
        let md5 = "0123456789abcdef0123456789abcdef";
        let sealed = seal_manifest_blob(&envelope(md5)).unwrap();
        let mut tampered = sealed.blob.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(open_manifest_blob(md5, &tampered).is_err());
        let mut bad_magic = sealed.blob.clone();
        bad_magic[0] = b'X';
        assert!(open_manifest_blob(md5, &bad_magic).is_err());
        assert!(open_manifest_blob(md5, &sealed.blob[..20]).is_err());
    }

    #[test]
    fn md5_hex_matches_known_vector() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }
}
