//! PhantomChat/Blossom AES-256-GCM wire layout: ciphertext followed by the
//! 16-byte authentication tag. The content address hashes these encrypted bytes.
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::crypto::{Error, Result};

// Deliberately no Debug: this value includes the file's secret key.
pub struct EncryptedFile {
    pub ciphertext: Vec<u8>,
    pub key: [u8; 32],
    pub iv: [u8; 12],
    pub sha256_hex: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn encrypt_file(plaintext: &[u8]) -> Result<EncryptedFile> {
    let mut key = [0; 32];
    let mut iv = [0; 12];
    rand::rng().fill_bytes(&mut key);
    rand::rng().fill_bytes(&mut iv);
    let ciphertext = encrypt(plaintext, &key, &iv)?;
    let sha256_hex = sha256_hex(&ciphertext);
    Ok(EncryptedFile {
        ciphertext,
        key,
        iv,
        sha256_hex,
    })
}

pub(super) fn encrypt(plaintext: &[u8], key: &[u8; 32], iv: &[u8; 12]) -> Result<Vec<u8>> {
    Aes256Gcm::new(key.into())
        .encrypt(Nonce::from_slice(iv), plaintext)
        .map_err(|_| Error::Encryption)
}

pub fn decrypt_file(
    ciphertext: &[u8],
    key: &[u8; 32],
    iv: &[u8; 12],
    expected_sha256: Option<&str>,
) -> Result<Vec<u8>> {
    if let Some(expected) = expected_sha256 {
        if !sha256_hex(ciphertext).eq_ignore_ascii_case(expected) {
            return Err(Error::ContentHash);
        }
    }
    if ciphertext.len() < 16 {
        return Err(Error::Decryption);
    }
    Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(iv), ciphertext)
        .map_err(|_| Error::Decryption)
}
