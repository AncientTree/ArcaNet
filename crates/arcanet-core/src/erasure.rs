use std::collections::HashMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use reed_solomon_erasure::galois_8::ReedSolomon;

use crate::{
    chunk_id_of, crypto, CoreError, CryptoInfo, ErasureInfo, Manifest, Result, ALG_AES_256_GCM,
    DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, DEFAULT_STRIPE_SIZE, GCM_TAG_LEN, MANIFEST_VERSION,
};

/// A single encrypted erasure-coded shard identified by its BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub id: String,
    pub data: Vec<u8>,
}

/// Result of [`encode_book`]: manifest plus all chunks ready to distribute.
#[derive(Debug, Clone)]
pub struct EncodedBook {
    pub manifest: Manifest,
    pub chunks: Vec<Chunk>,
}

/// Encode a book with the v0.1 defaults: 4 MiB stripes, RS(2, 2).
pub fn encode_book(
    plaintext: &[u8],
    title: impl Into<String>,
    author: impl Into<String>,
) -> Result<EncodedBook> {
    encode_book_with(
        plaintext,
        title,
        author,
        DEFAULT_STRIPE_SIZE,
        DEFAULT_DATA_SHARDS,
        DEFAULT_PARITY_SHARDS,
    )
}

/// Encode with explicit erasure parameters (used by tests and future RS(16,16)).
pub fn encode_book_with(
    plaintext: &[u8],
    title: impl Into<String>,
    author: impl Into<String>,
    stripe_size: u32,
    data_shards: u8,
    parity_shards: u8,
) -> Result<EncodedBook> {
    let k = data_shards as usize;
    let m = parity_shards as usize;
    if k == 0 || m == 0 || k + m > 255 {
        return Err(CoreError::InvalidManifest(format!(
            "invalid shard counts K={k}, M={m}"
        )));
    }
    let stripe_size_usize = stripe_size as usize;
    if stripe_size_usize == 0 || stripe_size_usize % k != 0 {
        return Err(CoreError::InvalidManifest(format!(
            "stripe_size {stripe_size} must be a non-zero multiple of K={k}"
        )));
    }
    let shard_len = stripe_size_usize / k;

    let key = crypto::random_key();
    let nonce = crypto::random_nonce();
    let ciphertext = crypto::encrypt(plaintext, &key, &nonce)?;
    let book_id = blake3::hash(plaintext).to_hex().to_string();

    // Pad the *ciphertext* (never the plaintext) up to a whole number of stripes.
    let stripe_count = ciphertext.len().div_ceil(stripe_size_usize);
    let mut padded = vec![0u8; stripe_count * stripe_size_usize];
    padded[..ciphertext.len()].copy_from_slice(&ciphertext);

    let rs = ReedSolomon::new(k, m).map_err(|e| CoreError::Erasure(e.to_string()))?;

    let mut stripes = Vec::with_capacity(stripe_count);
    let mut chunks = Vec::with_capacity(stripe_count * (k + m));
    for stripe_index in 0..stripe_count {
        let base = stripe_index * stripe_size_usize;
        let mut shards: Vec<Vec<u8>> = Vec::with_capacity(k + m);
        for i in 0..k {
            let start = base + i * shard_len;
            shards.push(padded[start..start + shard_len].to_vec());
        }
        for _ in 0..m {
            shards.push(vec![0u8; shard_len]);
        }
        rs.encode(&mut shards)
            .map_err(|e| CoreError::Erasure(e.to_string()))?;

        let mut stripe_ids = Vec::with_capacity(k + m);
        for data in shards {
            debug_assert_eq!(data.len(), shard_len);
            let id = chunk_id_of(&data);
            stripe_ids.push(id.clone());
            chunks.push(Chunk { id, data });
        }
        stripes.push(stripe_ids);
    }

    let manifest = Manifest {
        version: MANIFEST_VERSION,
        book_id,
        title: title.into(),
        author: author.into(),
        original_size: plaintext.len() as u64,
        crypto: CryptoInfo {
            alg: ALG_AES_256_GCM.to_string(),
            key_b64: BASE64.encode(key),
            nonce_b64: BASE64.encode(nonce),
        },
        erasure: ErasureInfo {
            stripe_size,
            data_shards,
            parity_shards,
        },
        stripes,
    };
    manifest.validate()?;
    Ok(EncodedBook { manifest, chunks })
}

/// Decode a book from its manifest and whichever chunks are available.
///
/// Provided chunks are hash-verified before use. Missing chunks are rebuilt
/// from any K valid shards of the stripe using Reed-Solomon.
pub fn decode_book(manifest: &Manifest, chunks: &HashMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    manifest.validate()?;

    let key = manifest.key()?;
    let nonce = manifest.nonce()?;
    let k = manifest.erasure.data_shards as usize;
    let m = manifest.erasure.parity_shards as usize;
    let stripes_count = manifest.stripes.len();
    let shard_len = manifest.shard_len();
    let stripe_size = manifest.erasure.stripe_size as usize;

    let rs = ReedSolomon::new(k, m).map_err(|e| CoreError::Erasure(e.to_string()))?;

    let mut padded_ciphertext = Vec::with_capacity(stripes_count * stripe_size);
    for (stripe_index, stripe_ids) in manifest.stripes.iter().enumerate() {
        let mut shards: Vec<Option<Vec<u8>>> = vec![None; k + m];
        let mut present_count = 0usize;
        let mut seen_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();

        for (shard_index, id) in stripe_ids.iter().enumerate() {
            if !seen_ids.insert(id.as_str()) {
                // The same chunk id listed twice in a stripe only counts once.
                continue;
            }
            if let Some(data) = chunks.get(id) {
                if data.len() != shard_len {
                    return Err(CoreError::ChunkLength(id.clone()));
                }
                if chunk_id_of(data) != *id {
                    return Err(CoreError::ChunkIntegrity {
                        chunk_id: id.clone(),
                    });
                }
                shards[shard_index] = Some(data.clone());
                present_count += 1;
            }
        }

        if present_count < k {
            return Err(CoreError::InsufficientShards {
                stripe: stripe_index,
                have: present_count,
                need: k,
            });
        }

        // Reconstruct the data shards if any of them are missing.
        if shards[..k].iter().any(Option::is_none) {
            rs.reconstruct_data(&mut shards)
                .map_err(|e| CoreError::Erasure(e.to_string()))?;
        }

        for shard in shards.into_iter().take(k) {
            let shard = shard.ok_or_else(|| CoreError::Erasure("missing data shard".into()))?;
            padded_ciphertext.extend_from_slice(&shard);
        }
    }

    let ciphertext_len = (manifest.original_size as usize)
        .checked_add(GCM_TAG_LEN)
        .ok_or_else(|| CoreError::InvalidManifest("original_size overflow".into()))?;
    if padded_ciphertext.len() < ciphertext_len {
        return Err(CoreError::SizeMismatch {
            expected: ciphertext_len as u64,
            actual: padded_ciphertext.len(),
        });
    }
    padded_ciphertext.truncate(ciphertext_len);

    let plaintext = crypto::decrypt(&padded_ciphertext, &key, &nonce)?;
    if plaintext.len() as u64 != manifest.original_size {
        return Err(CoreError::SizeMismatch {
            expected: manifest.original_size,
            actual: plaintext.len(),
        });
    }
    let actual_book_id = blake3::hash(&plaintext).to_hex().to_string();
    if actual_book_id != manifest.book_id {
        return Err(CoreError::BookHashMismatch {
            expected: manifest.book_id.clone(),
            actual: actual_book_id,
        });
    }
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::is_valid_chunk_id;

    const SMALL_STRIPE: u32 = 64 * 1024;

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push((state >> 33) as u8);
        }
        out
    }

    fn small_encode(data: &[u8]) -> EncodedBook {
        encode_book_with(data, "title", "author", SMALL_STRIPE, 2, 2).unwrap()
    }

    fn map_of(book: &EncodedBook) -> HashMap<String, Vec<u8>> {
        book.chunks
            .iter()
            .map(|c| (c.id.clone(), c.data.clone()))
            .collect()
    }

    #[test]
    fn stripe_geometry_boundaries() {
        // ciphertext_len = plaintext_len + 16
        let sizes = [
            0usize,
            SMALL_STRIPE as usize - GCM_TAG_LEN, // exactly 1 stripe
            SMALL_STRIPE as usize - GCM_TAG_LEN + 1, // spills into stripe 2
            SMALL_STRIPE as usize + 1,
            SMALL_STRIPE as usize * 2 + 123,
        ];
        for size in sizes {
            let plaintext = pseudo_random(size, 7);
            let book = small_encode(&plaintext);
            let ciphertext_len = size + GCM_TAG_LEN;
            let expected_stripes = ciphertext_len.div_ceil(SMALL_STRIPE as usize);
            assert_eq!(book.manifest.stripes.len(), expected_stripes, "size {size}");
            assert_eq!(book.chunks.len(), expected_stripes * 4, "size {size}");
            assert_eq!(book.manifest.original_size, size as u64);
            assert_eq!(book.manifest.shard_len(), SMALL_STRIPE as usize / 2);
            for stripe in &book.manifest.stripes {
                assert_eq!(stripe.len(), 4);
                for id in stripe {
                    assert!(is_valid_chunk_id(id));
                }
            }
            for chunk in &book.chunks {
                assert_eq!(chunk.data.len(), SMALL_STRIPE as usize / 2);
                assert_eq!(chunk.id, chunk_id_of(&chunk.data));
            }
            assert_eq!(
                book.manifest.book_id,
                blake3::hash(&plaintext).to_hex().to_string()
            );

            let restored = decode_book(&book.manifest, &map_of(&book)).unwrap();
            assert_eq!(restored, plaintext, "size {size}");
        }
    }

    #[test]
    fn padding_is_applied_after_encryption() {
        // Plaintext filled with a recognizable byte; padding bytes of the last
        // stripe must be zero and not affect decryption.
        let plaintext = vec![0xABu8; 1000];
        let book = small_encode(&plaintext);
        assert_eq!(book.manifest.stripes.len(), 1);
        // Concatenating data shards yields the 64 KiB padded ciphertext.
        let data_shards: Vec<u8> = book.chunks[..2]
            .iter()
            .flat_map(|c| c.data.clone())
            .collect();
        assert_eq!(data_shards.len(), SMALL_STRIPE as usize);
        let ciphertext_len = plaintext.len() + GCM_TAG_LEN;
        assert!(data_shards[ciphertext_len..].iter().all(|&b| b == 0));
    }

    #[test]
    fn any_two_missing_shards_are_recovered() {
        let plaintext = pseudo_random(SMALL_STRIPE as usize * 2 + 500, 42);
        let book = small_encode(&plaintext);
        assert_eq!(book.manifest.stripes.len(), 3);

        for (drop_a, drop_b) in [(0usize, 1usize), (0, 3), (1, 2), (2, 3)] {
            let mut chunks = map_of(&book);
            for stripe in &book.manifest.stripes {
                assert!(chunks.remove(&stripe[drop_a]).is_some());
                assert!(chunks.remove(&stripe[drop_b]).is_some());
            }
            let restored = decode_book(&book.manifest, &chunks).unwrap();
            assert_eq!(restored, plaintext, "dropped shards {drop_a},{drop_b}");
        }
    }

    #[test]
    fn three_missing_shards_fail() {
        let plaintext = pseudo_random(1000, 1);
        let book = small_encode(&plaintext);
        let mut chunks = map_of(&book);
        for id in &book.manifest.stripes[0][..3] {
            chunks.remove(id);
        }
        let err = decode_book(&book.manifest, &chunks).unwrap_err();
        assert!(matches!(
            err,
            CoreError::InsufficientShards {
                stripe: 0,
                have: 1,
                need: 2
            }
        ));
    }

    #[test]
    fn corrupted_chunk_is_rejected() {
        let plaintext = pseudo_random(1000, 2);
        let book = small_encode(&plaintext);
        let mut chunks = map_of(&book);
        let victim = &book.manifest.stripes[0][0];
        let data = chunks.get_mut(victim).unwrap();
        data[0] ^= 0xFF;
        let err = decode_book(&book.manifest, &chunks).unwrap_err();
        assert!(matches!(err, CoreError::ChunkIntegrity { .. }));
    }

    #[test]
    fn duplicate_chunk_id_does_not_count_twice() {
        // Build a manifest claiming the same chunk appears twice in a stripe:
        // it should only count once towards the K threshold.
        let plaintext = pseudo_random(1000, 3);
        let book = small_encode(&plaintext);
        let id = book.manifest.stripes[0][0].clone();
        let mut manifest = book.manifest.clone();
        manifest.stripes[0][1] = id.clone();
        // Recompute the digest the manifest describes? No: keep stripes valid
        // and only supply one real chunk plus one unrelated valid chunk.
        let mut chunks = HashMap::new();
        chunks.insert(id, book.chunks[0].data.clone());
        let err = decode_book(&manifest, &chunks).unwrap_err();
        assert!(matches!(
            err,
            CoreError::InsufficientShards {
                stripe: 0,
                have: 1,
                need: 2
            }
        ));
    }

    #[test]
    fn tampered_book_id_or_size_is_rejected() {
        let plaintext = pseudo_random(1000, 4);
        let book = small_encode(&plaintext);

        let mut bad_hash = book.manifest.clone();
        bad_hash.book_id = "0".repeat(64);
        let err = decode_book(&bad_hash, &map_of(&book)).unwrap_err();
        assert!(matches!(err, CoreError::BookHashMismatch { .. }));

        let mut bad_size = book.manifest.clone();
        bad_size.original_size += 1;
        // This changes the expected stripe count too if it crosses a boundary;
        // 1000+16=1016 is far below 64 KiB so stripe count stays 1.
        let err = decode_book(&bad_size, &map_of(&book)).unwrap_err();
        assert!(matches!(
            err,
            CoreError::SizeMismatch { .. } | CoreError::Decrypt
        ));
    }

    #[test]
    fn default_encode_book_roundtrip() {
        let plaintext = pseudo_random(128 * 1024, 9);
        let book = encode_book(&plaintext, "资治通鉴", "司马光").unwrap();
        assert_eq!(book.manifest.stripes.len(), 1);
        assert_eq!(book.chunks.len(), 4);
        assert_eq!(book.chunks[0].data.len(), 2 * 1024 * 1024);
        let restored = decode_book(&book.manifest, &map_of(&book)).unwrap();
        assert_eq!(restored, plaintext);
    }
}
