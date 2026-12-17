//! The app key the sidecar encrypts stored API keys with (app/host/cipher.ts).
//!
//! Electron's safeStorage kept a key in the OS keystore and encrypted in
//! process. Same here: 32 random bytes live in the macOS Keychain, the Windows
//! Credential Manager or the Linux Secret Service, created on first use. No
//! keystore (a Linux session without a Secret Service) means no key, and the
//! settings then refuse to store API keys at all, as Electron did for its
//! `basic_text` fallback.

use base64::{engine::general_purpose::STANDARD, Engine};

const SERVICE: &str = "ai.phantomyard.desktop";
const ACCOUNT: &str = "app-key";

/// Valid only if it decodes to exactly 32 bytes.
pub fn is_valid_key(encoded: &str) -> bool {
    STANDARD
        .decode(encoded)
        .map(|k| k.len() == 32)
        .unwrap_or(false)
}

pub fn new_key() -> String {
    let bytes: [u8; 32] = rand::random();
    STANDARD.encode(bytes)
}

/// The app key as base64, creating it on first use. None when this desktop
/// has no usable keystore.
pub fn app_key() -> Option<String> {
    let entry = keyring::Entry::new(SERVICE, ACCOUNT).ok()?;
    match entry.get_password() {
        Ok(existing) if is_valid_key(&existing) => Some(existing),
        // A missing or malformed entry: anything encrypted with it is already
        // unreadable, so a fresh key costs nothing more.
        Ok(_) | Err(keyring::Error::NoEntry) => {
            let key = new_key();
            entry.set_password(&key).ok()?;
            // Read back: some backends accept a write they cannot keep.
            match entry.get_password() {
                Ok(stored) if stored == key => Some(key),
                _ => None,
            }
        }
        Err(err) => {
            log::warn!("no OS keystore, API keys will not be stored: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_32_random_bytes() {
        let a = new_key();
        assert!(is_valid_key(&a));
        assert_ne!(a, new_key());
        assert!(!is_valid_key("c2hvcnQ="));
        assert!(!is_valid_key("not base64!"));
    }
}
