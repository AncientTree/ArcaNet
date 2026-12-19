use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use rand::{rngs::OsRng, RngCore};

use crate::{CoreError, Result, FILE_KEY_LEN, NONCE_LEN};

pub fn random_key() -> [u8; FILE_KEY_LEN] {
    let mut key = [0u8; FILE_KEY_LEN];
    OsRng.fill_bytes(&mut key);
    key
}

pub fn random_nonce() -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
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
    fn roundtrip_and_ciphertext_length() {
        let key = random_key();
        let nonce = random_nonce();
        let plaintext = b"ArcaNet M2 encrypted payload";
        let ciphertext = encrypt(plaintext, &key, &nonce).unwrap();
        assert_eq!(ciphertext.len(), plaintext.len() + crate::GCM_TAG_LEN);
        assert_eq!(decrypt(&ciphertext, &key, &nonce).unwrap(), plaintext);
    }

    #[test]
    fn empty_plaintext_roundtrip() {
        let key = random_key();
        let nonce = random_nonce();
        let ciphertext = encrypt(&[], &key, &nonce).unwrap();
        assert_eq!(ciphertext.len(), crate::GCM_TAG_LEN);
        assert!(decrypt(&ciphertext, &key, &nonce).unwrap().is_empty());
    }

    #[test]
    fn wrong_key_or_nonce_fails() {
        let key = random_key();
        let nonce = random_nonce();
        let ciphertext = encrypt(b"secret", &key, &nonce).unwrap();

        let other_key = random_key();
        assert!(decrypt(&ciphertext, &other_key, &nonce).is_err());

        let other_nonce = random_nonce();
        assert!(decrypt(&ciphertext, &key, &other_nonce).is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let key = random_key();
        let nonce = random_nonce();
        let mut ciphertext = encrypt(b"secret payload", &key, &nonce).unwrap();
        let last = ciphertext.len() - 1;
        ciphertext[last] ^= 0x01;
        assert!(decrypt(&ciphertext, &key, &nonce).is_err());
    }
}
