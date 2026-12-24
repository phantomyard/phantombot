//! The [`KeyCipher`] the desktop settings encrypt their API keys with
//! (`app/host/cipher.ts`).
//!
//! The shell owns a random 32-byte app key in the OS keystore (macOS Keychain,
//! Windows Credential Manager, Linux Secret Service). With no keystore there
//! is no key and [`KeyCipher::available`] is false: the settings then refuse
//! to store a key at all.
//!
//! Format: `0x01 | 12-byte IV | AES-256-GCM ciphertext | 16-byte tag`.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use zeroize::Zeroizing;

use super::KeyCipher;

const VERSION: u8 = 1;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const NO_KEYSTORE: &str = "no OS keystore: keys are not stored";

pub struct AppKeyCipher(Option<Zeroizing<[u8; 32]>>);

impl AppKeyCipher {
    /// Any key that is not 32 bytes counts as no keystore.
    pub fn new(app_key: Option<&[u8]>) -> Self {
        Self(
            app_key
                .and_then(|key| <[u8; 32]>::try_from(key).ok())
                .map(Zeroizing::new),
        )
    }

    fn aead(&self) -> Result<Aes256Gcm, String> {
        let key = self.0.as_ref().ok_or(NO_KEYSTORE)?;
        Ok(Aes256Gcm::new((&**key).into()))
    }
}

impl KeyCipher for AppKeyCipher {
    fn available(&self) -> bool {
        self.0.is_some()
    }

    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, String> {
        let aead = self.aead()?;
        let iv: [u8; IV_BYTES] = rand::random();
        let body = aead
            .encrypt(Nonce::from_slice(&iv), plain.as_bytes())
            .map_err(|_| "could not encrypt the key".to_owned())?;
        Ok([&[VERSION], &iv[..], &body].concat())
    }

    fn decrypt(&self, encrypted: &[u8]) -> Result<String, String> {
        let aead = self.aead()?;
        if encrypted.len() < 1 + IV_BYTES + TAG_BYTES || encrypted[0] != VERSION {
            return Err("unrecognised encrypted key".into());
        }
        let (iv, body) = encrypted[1..].split_at(IV_BYTES);
        let plain = aead
            .decrypt(Nonce::from_slice(iv), body)
            .map_err(|_| "could not decrypt the key".to_owned())?;
        Ok(String::from_utf8_lossy(&plain).into_owned())
    }
}

/// The app key as the shell keeps it in the keystore: base64 of 32 bytes.
/// Anything else counts as no key.
pub fn decode_app_key(raw: Option<&str>) -> Option<Zeroizing<Vec<u8>>> {
    let key = Zeroizing::new(STANDARD.decode(raw?).ok()?);
    (key.len() == 32).then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(byte: u8) -> AppKeyCipher {
        AppKeyCipher::new(Some(&[byte; 32]))
    }

    #[test]
    fn round_trips_with_the_os_keystore_key_and_never_stores_plain_text() {
        let cipher = cipher(3);
        assert!(cipher.available());
        let sealed = cipher.encrypt("sk-or-secret").unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("sk-or-secret"));
        assert_eq!(cipher.decrypt(&sealed).unwrap(), "sk-or-secret");
        assert_ne!(cipher.encrypt("sk-or-secret").unwrap(), sealed);
    }

    /// Written by `createKeyCipher(Buffer.alloc(32, 7))` in the TypeScript host.
    #[test]
    fn opens_a_key_the_typescript_host_sealed() {
        let sealed = STANDARD
            .decode("AecxCrelKCRsvpIkwkinW7698TtczBAHFQmh+6j/yqCYxa5XMQ==")
            .unwrap();
        assert_eq!(cipher(7).decrypt(&sealed).unwrap(), "sk-dm-é");
    }

    #[test]
    fn rejects_a_tampered_blob_and_a_different_key() {
        let sealed = cipher(3).encrypt("k").unwrap();
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(cipher(3).decrypt(&flipped).is_err());
        assert!(cipher(4).decrypt(&sealed).is_err());
        assert!(cipher(3).decrypt(&sealed[..20]).is_err());
        let mut other_version = sealed;
        other_version[0] = 2;
        assert_eq!(
            cipher(3).decrypt(&other_version).unwrap_err(),
            "unrecognised encrypted key"
        );
    }

    #[test]
    fn without_a_keystore_it_is_unavailable_and_refuses_to_encrypt() {
        for key in [None, Some(&[1u8; 16][..])] {
            let cipher = AppKeyCipher::new(key);
            assert!(!cipher.available());
            assert!(cipher.encrypt("k").is_err());
        }
    }

    #[test]
    fn only_a_32_byte_key_counts() {
        let key = [9u8; 32];
        let raw = STANDARD.encode(key);
        assert_eq!(decode_app_key(Some(&raw)).unwrap()[..], key);
        for bad in [None, Some("c2hvcnQ="), Some("not base64")] {
            assert!(decode_app_key(bad).is_none());
        }
    }
}
