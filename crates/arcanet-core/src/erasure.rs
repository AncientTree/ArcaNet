use std::collections::HashMap;

use md5::Md5;
use reed_solomon_erasure::galois_8::ReedSolomon;
use sha2::{Digest, Sha256};

use crate::{
    canonical_shard_size, chunk_id_of, crypto, CoreError, CoreManifest, CryptoInfo, ErasureInfo,
    Result, ALG_AES_256_GCM, DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, GCM_TAG_LEN,
    KEY_DERIVATION_V1, MANIFEST_VERSION, NONCE_DERIVATION_V1, PROFILE_CHUNKING_V1,
};

/// A single encrypted erasure-coded shard identified by its BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub id: String,
    pub data: Vec<u8>,
}

/// Result of [`encode_book`]: manifest plus all deterministic chunks.
#[derive(Debug, Clone)]
pub struct EncodedBook {
    pub manifest: CoreManifest,
    pub chunks: Vec<Chunk>,
    pub md5: String,
    pub sha256: String,
}

/// Result of [`encode_book_chunks`]: manifest and hashes without retaining
/// all chunk payloads in memory.
#[derive(Debug, Clone)]
pub struct EncodedBookMeta {
    pub manifest: CoreManifest,
    pub md5: String,
    pub sha256: String,
    pub chunk_count: usize,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn md5_hex(data: &[u8]) -> String {
    hex_encode(&Md5::digest(data))
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

/// Deterministically encode a plaintext into Canonical Profile v1 chunks.
///
/// Key/nonce are derived from `book_id = BLAKE3(plaintext)`; shard sizing is a
/// pure function of the plaintext size, so the same file always produces the
/// exact same ciphertext, chunks and manifest on every platform/version.
pub fn encode_book(plaintext: &[u8]) -> Result<EncodedBook> {
    let mut chunks = Vec::new();
    let meta = encode_book_inner(plaintext, |chunk| {
        chunks.push(chunk);
        Ok(())
    })?;
    Ok(EncodedBook {
        manifest: meta.manifest,
        chunks,
        md5: meta.md5,
        sha256: meta.sha256,
    })
}

/// Encode a plaintext and hand each chunk to `on_chunk` as it is produced.
/// Only the plaintext, ciphertext buffer and one stripe are held in memory,
/// which keeps multi-GB imports bounded.
pub fn encode_book_chunks<F>(plaintext: &[u8], on_chunk: F) -> Result<EncodedBookMeta>
where
    F: FnMut(Chunk) -> Result<()>,
{
    encode_book_inner(plaintext, on_chunk)
}

fn encode_book_inner<F>(plaintext: &[u8], mut on_chunk: F) -> Result<EncodedBookMeta>
where
    F: FnMut(Chunk) -> Result<()>,
{
    let k = DEFAULT_DATA_SHARDS as usize;
    let m = DEFAULT_PARITY_SHARDS as usize;
    let book_id = blake3::hash(plaintext).to_hex().to_string();

    let key = crypto::derive_key(&book_id);
    let nonce = crypto::derive_nonce(&book_id);
    let mut ciphertext = crypto::encrypt(plaintext, &key, &nonce)?;

    let shard_len = canonical_shard_size(plaintext.len() as u64);
    let stripe_size = shard_len * k;
    let stripe_count = ciphertext.len().div_ceil(stripe_size);
    ciphertext.resize(stripe_count * stripe_size, 0);

    let rs = ReedSolomon::new(k, m).map_err(|e| CoreError::Erasure(e.to_string()))?;
    let mut stripes = Vec::with_capacity(stripe_count);
    let mut chunk_count = 0usize;
    for stripe_index in 0..stripe_count {
        let base = stripe_index * stripe_size;
        let mut shards: Vec<Vec<u8>> = Vec::with_capacity(k + m);
        for i in 0..k {
            let start = base + i * shard_len;
            shards.push(ciphertext[start..start + shard_len].to_vec());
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
            chunk_count += 1;
            on_chunk(Chunk { id, data })?;
        }
        stripes.push(stripe_ids);
    }

    let manifest = CoreManifest {
        version: MANIFEST_VERSION,
        profile: PROFILE_CHUNKING_V1.to_string(),
        book_id,
        original_size: plaintext.len() as u64,
        crypto: CryptoInfo {
            alg: ALG_AES_256_GCM.to_string(),
            key_derivation: KEY_DERIVATION_V1.to_string(),
            nonce_derivation: NONCE_DERIVATION_V1.to_string(),
        },
        erasure: ErasureInfo {
            stripe_size: stripe_size as u32,
            data_shards: DEFAULT_DATA_SHARDS,
            parity_shards: DEFAULT_PARITY_SHARDS,
        },
        stripes,
    };
    manifest.validate()?;
    Ok(EncodedBookMeta {
        md5: md5_hex(plaintext),
        sha256: sha256_hex(plaintext),
        manifest,
        chunk_count,
    })
}

/// Decode a book from its core manifest and whichever chunks are available.
///
/// Provided chunks are hash-verified before use. Missing chunks are rebuilt
/// from any K valid shards of the stripe using Reed-Solomon.
pub fn decode_book(manifest: &CoreManifest, chunks: &HashMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    manifest.validate()?;

    let key = crypto::derive_key(&manifest.book_id);
    let nonce = crypto::derive_nonce(&manifest.book_id);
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
    use crate::manifest::{canonical_stripe_size, is_valid_chunk_id};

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

    fn map_of(book: &EncodedBook) -> HashMap<String, Vec<u8>> {
        book.chunks
            .iter()
            .map(|c| (c.id.clone(), c.data.clone()))
            .collect()
    }

    #[test]
    fn adaptive_geometry_small_files_avoid_2mib_padding() {
        let sizes = [
            0usize,
            1,
            4095,
            10 * 1024,
            100 * 1024,
            500 * 1024,
            1_500_000,
        ];
        for size in sizes {
            let plaintext = pseudo_random(size, 7);
            let book = encode_book(&plaintext).unwrap();
            let ciphertext_len = size + GCM_TAG_LEN;
            let shard_len = canonical_shard_size(size as u64);
            let stripe_size = canonical_stripe_size(size as u64);
            let expected_stripes = ciphertext_len.div_ceil(stripe_size);
            assert_eq!(book.manifest.shard_len(), shard_len, "size {size}");
            assert_eq!(book.manifest.erasure.stripe_size as usize, stripe_size);
            assert_eq!(book.manifest.stripes.len(), expected_stripes, "size {size}");
            assert_eq!(book.chunks.len(), expected_stripes * 4, "size {size}");
            assert_eq!(book.manifest.original_size, size as u64);
            assert!(shard_len <= 262_144);
            for chunk in &book.chunks {
                assert_eq!(chunk.data.len(), shard_len);
                assert_eq!(chunk.id, chunk_id_of(&chunk.data));
                assert!(is_valid_chunk_id(&chunk.id));
            }
            assert!(book.manifest.validate().is_ok());
            let restored = decode_book(&book.manifest, &map_of(&book)).unwrap();
            assert_eq!(restored, plaintext, "size {size}");
        }
    }

    #[test]
    fn ten_kib_file_uses_small_shards() {
        let plaintext = pseudo_random(10 * 1024, 1);
        let book = encode_book(&plaintext).unwrap();
        assert_eq!(book.chunks.len(), 4);
        assert_eq!(book.chunks[0].data.len(), 8192);
        assert_eq!(book.manifest.erasure.stripe_size, 16384);
    }

    #[test]
    fn encoding_is_deterministic_across_runs() {
        let plaintext = pseudo_random(200_000, 42);
        let a = encode_book(&plaintext).unwrap();
        let b = encode_book(&plaintext).unwrap();
        assert_eq!(a.manifest, b.manifest);
        assert_eq!(a.chunks, b.chunks);
        assert_eq!(
            a.manifest.manifest_id().unwrap(),
            b.manifest.manifest_id().unwrap()
        );
        assert_eq!(a.md5, b.md5);
        assert_eq!(a.sha256, b.sha256);
    }

    #[test]
    fn different_content_changes_identity() {
        let a = encode_book(b"one").unwrap();
        let b = encode_book(b"two").unwrap();
        assert_ne!(a.manifest.book_id, b.manifest.book_id);
        assert_ne!(a.manifest.stripes, b.manifest.stripes);
    }

    #[test]
    fn padding_is_applied_after_encryption_and_bounded() {
        let plaintext = vec![0xABu8; 1000];
        let book = encode_book(&plaintext).unwrap();
        let shard_len = book.manifest.shard_len();
        assert_eq!(shard_len, 4096);
        let data_shards: Vec<u8> = book.chunks[..2]
            .iter()
            .flat_map(|c| c.data.clone())
            .collect();
        assert_eq!(data_shards.len(), 8192);
        let ciphertext_len = plaintext.len() + GCM_TAG_LEN;
        assert!(data_shards[ciphertext_len..].iter().all(|&b| b == 0));
        assert!(data_shards.len() - ciphertext_len < 8192);
    }

    #[test]
    fn any_two_missing_shards_are_recovered() {
        let plaintext = pseudo_random(1_500_000, 42); // multi-stripe
        let book = encode_book(&plaintext).unwrap();
        assert!(book.manifest.stripes.len() >= 2);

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
        let book = encode_book(&plaintext).unwrap();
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
        let book = encode_book(&plaintext).unwrap();
        let mut chunks = map_of(&book);
        let victim = &book.manifest.stripes[0][0];
        let data = chunks.get_mut(victim).unwrap();
        data[0] ^= 0xFF;
        let err = decode_book(&book.manifest, &chunks).unwrap_err();
        assert!(matches!(err, CoreError::ChunkIntegrity { .. }));
    }

    #[test]
    fn duplicate_chunk_id_does_not_count_twice() {
        let plaintext = pseudo_random(1000, 3);
        let book = encode_book(&plaintext).unwrap();
        let id = book.manifest.stripes[0][0].clone();
        let mut manifest = book.manifest.clone();
        manifest.stripes[0][1] = id.clone();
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
        let book = encode_book(&plaintext).unwrap();

        let mut bad_hash = book.manifest.clone();
        bad_hash.book_id = "0".repeat(64);
        let err = decode_book(&bad_hash, &map_of(&book)).unwrap_err();
        // Changing book_id also changes the derived key/nonce, so GCM
        // authentication fails before the hash comparison.
        assert!(matches!(
            err,
            CoreError::BookHashMismatch { .. } | CoreError::Decrypt
        ));

        let mut bad_size = book.manifest.clone();
        bad_size.original_size += 1;
        let err = decode_book(&bad_size, &map_of(&book)).unwrap_err();
        assert!(matches!(
            err,
            CoreError::SizeMismatch { .. } | CoreError::Decrypt
        ));
    }

    #[test]
    fn golden_vector_v1() {
        // Locks the canonical profile v1 across platforms and versions.
        let plaintext = b"ArcaNet canonical profile v1 golden vector\n";
        let book = encode_book(plaintext).unwrap();
        let book_id = "5f7d241c95d68dae49f5f2e06851479aae4bdcc0a7da850fa9414b211d235bc0";
        assert_eq!(book.manifest.book_id, book_id);
        assert_eq!(book.md5, "7162a350f6c130c77148f8867e08e9f6");
        assert_eq!(
            book.sha256,
            "0d1e4da725f9a73597750916255730abd21e7ecc15157535a5299dba5c3fc5ad"
        );
        assert_eq!(
            book.manifest.manifest_id().unwrap(),
            "a58199f89228ce545052acd494a9e8544ce803c6c2add9461f14197aed003322"
        );
        assert_eq!(
            hex_encode(&crypto::derive_key(book_id)),
            "fea1f6c995eafd002942782222fa59726bffb012055518f83a39c0259af16b89"
        );
        assert_eq!(
            hex_encode(&crypto::derive_nonce(book_id)),
            "1d1a66f9043251723c2c66f7"
        );
        assert_eq!(book.manifest.erasure.stripe_size, 8192);
        assert_eq!(book.manifest.shard_len(), 4096);
        let expected_chunks = [
            "705621c720038224a8482c70c67f6d421c356692f6812bc58c2247cfb3c55e12",
            "b6fb73fc46938c981e2b0b4b1ef282adcfc89854d01bfe3972fdc4785b41b2c7",
            "ee4f9b0ca3fbdece526c80511fc86d1c7a8c239bfa17eae358dbf56bc8fcea4d",
            "08fd92d558876ddc3b2d20e232ffec5330215a7dd32f91cbcea86858ad2f8890",
        ];
        let actual: Vec<&str> = book.chunks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(actual, expected_chunks);
    }
}
