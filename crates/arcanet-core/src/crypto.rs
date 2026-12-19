use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};

use crate::{CoreError, Result};

pub const FILE_KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;

pub const KEY_DERIVE_CONTEXT: &str = "arcanet/file-key/v1";
pub const NONCE_DERIVE_CONTEXT: &str = "arcanet/file-nonce/v1";

/// Derive the deterministic 32-byte AES key from the content identity `book_id`.
pub fn derive_key(book_id: &str) -> [u8; FILE_KEY_LEN] {
    blake3::derive_key(KEY_DERIVE_CONTEXT, book_id.as_bytes())
}

/// Derive the deterministic 12-byte nonce from `book_id`.
pub fn derive_nonce(book_id: &str) -> [u8; NONCE_LEN] {
    let full = blake3::derive_key(NONCE_DERIVE_CONTEXT, book_id.as_bytes());
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&full[..NONCE_LEN]);
    nonce
}

/// Encrypts `plaintext` with AES-256-GCM. Output is `plaintext || 16-byte tag`.
pub fn encrypt(
    plaintext: &[u8],
    key: &[u8; FILE_KEY_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CoreError::Encrypt)?;
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .map_err(|_| CoreError::Encrypt)
}

/// Decrypts AES-256-GCM ciphertext produced by [`encrypt`], authenticating the tag.
pub fn decrypt(
    ciphertext: &[u8],
    key: &[u8; FILE_KEY_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CoreError::Decrypt)?;
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| CoreError::Decrypt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivation_is_deterministic_and_content_bound() {
        let book_id = "a".repeat(64);
        assert_eq!(derive_key(&book_id), derive_key(&book_id));
        assert_eq!(derive_nonce(&book_id), derive_nonce(&book_id));
        let other = "b".repeat(64);
        assert_ne!(derive_key(&book_id), derive_key(&other));
        assert_ne!(derive_nonce(&book_id), derive_nonce(&other));
    }

    #[test]
    fn roundtrip_and_ciphertext_length() {
        let book_id = "c".repeat(64);
        let key = derive_key(&book_id);
        let nonce = derive_nonce(&book_id);
        let plaintext = b"ArcaNet canonical encrypted payload";
        let ciphertext = encrypt(plaintext, &key, &nonce).unwrap();
        assert_eq!(ciphertext.len(), plaintext.len() + crate::GCM_TAG_LEN);
        assert_eq!(decrypt(&ciphertext, &key, &nonce).unwrap(), plaintext);
    }

    #[test]
    fn empty_plaintext_roundtrip() {
        let book_id = "d".repeat(64);
        let key = derive_key(&book_id);
        let nonce = derive_nonce(&book_id);
        let ciphertext = encrypt(&[], &key, &nonce).unwrap();
        assert_eq!(ciphertext.len(), crate::GCM_TAG_LEN);
        assert!(decrypt(&ciphertext, &key, &nonce).unwrap().is_empty());
    }

    #[test]
    fn wrong_key_or_nonce_fails() {
        let key = derive_key(&"a".repeat(64));
        let nonce = derive_nonce(&"a".repeat(64));
        let ciphertext = encrypt(b"secret", &key, &nonce).unwrap();

        let other_key = derive_key(&"b".repeat(64));
        assert!(decrypt(&ciphertext, &other_key, &nonce).is_err());

        let other_nonce = derive_nonce(&"b".repeat(64));
        assert!(decrypt(&ciphertext, &key, &other_nonce).is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let key = derive_key(&"a".repeat(64));
        let nonce = derive_nonce(&"a".repeat(64));
        let mut ciphertext = encrypt(b"secret payload", &key, &nonce).unwrap();
        let last = ciphertext.len() - 1;
        ciphertext[last] ^= 0x01;
        assert!(decrypt(&ciphertext, &key, &nonce).is_err());
    }
}
