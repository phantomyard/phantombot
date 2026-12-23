//! PhantomChat media: AES-256-GCM encrypt a file for Blossom upload
//! (`src/channels/phantomchat/fileEncrypt.ts`).
//!
//! Egress counterpart to `blossomFetch.ts` (which decrypts). The PWA encrypts
//! with Web Crypto `AES-GCM`, which APPENDS the 128-bit (16-byte) auth tag to
//! the ciphertext (output is `ciphertext‖tag`). Node's GCM produces the tag
//! separately via `getAuthTag()` and concatenates it by hand — the same layout
//! every other engine has to reproduce, because the PWA's decrypt path splits
//! the trailing 16 bytes off before decrypting.
//!
//!   - 256-bit key (32 bytes), 96-bit IV (12 bytes), both fresh per file and
//!     hex-encoded onto the wire (they travel inside the NIP-17 gift-wrap, so
//!     only the recipient can decrypt).
//!   - The Blossom content address is the sha256 of the ENCRYPTED bytes — the
//!     same value the recipient verifies before spending a decrypt on the blob.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use sha2::{Digest, Sha256};

const KEY_BYTES: usize = 32;
const IV_BYTES: usize = 12;

/// `EncryptedFile`: ciphertext‖tag, the fresh key and IV (hex) and the
/// content address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedFile {
    /// `ciphertext‖tag` — the exact byte layout Web Crypto AES-GCM produces.
    pub ciphertext: Vec<u8>,
    /// Fresh 256-bit key, hex (travels inside the gift-wrap envelope).
    pub key_hex: String,
    /// Fresh 96-bit IV, hex.
    pub iv_hex: String,
    /// sha256 of `ciphertext` — the Blossom content address.
    pub sha256_hex: String,
}

/// `encryptFileBytes`: fresh random key and IV, `ciphertext‖tag`, and the
/// sha256 of the encrypted bytes.
pub fn encrypt_file_bytes(plaintext: &[u8]) -> EncryptedFile {
    let key: [u8; KEY_BYTES] = rand::random();
    let iv: [u8; IV_BYTES] = rand::random();
    encrypt_file_bytes_with_key(plaintext, &key, &iv)
}

/// The deterministic core: encrypt with a caller-supplied key and IV. The
/// random draw above is the only thing TypeScript does inline, so tests pin
/// the byte layout through this entry point.
pub fn encrypt_file_bytes_with_key(
    plaintext: &[u8],
    key: &[u8; KEY_BYTES],
    iv: &[u8; IV_BYTES],
) -> EncryptedFile {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    // aes-gcm's `encrypt` returns ciphertext‖tag, the Web Crypto layout.
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(iv), plaintext)
        .expect("AES-256-GCM with a 96-bit nonce cannot fail to encrypt");
    let sha256_hex = sha256_hex(&ciphertext);
    EncryptedFile {
        ciphertext,
        key_hex: hex_encode(key),
        iv_hex: hex_encode(iv),
        sha256_hex,
    }
}

/// sha256 of `bytes`, lowercase hex — `createHash("sha256").update(..).digest("hex")`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

/// `Buffer.toString("hex")`: lowercase, two digits per byte, no prefix.
fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypts_to_the_web_crypto_layout() {
        // Vector generated with node's createCipheriv("aes-256-gcm") +
        // getAuthTag() concatenated, i.e. the exact wire bytes the PWA decrypts.
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let iv: [u8; 12] = std::array::from_fn(|i| 100 + i as u8);
        let out = encrypt_file_bytes_with_key(b"hello phantomchat", &key, &iv);
        assert_eq!(
            out.key_hex,
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        );
        assert_eq!(out.iv_hex, "6465666768696a6b6c6d6e6f");
        assert_eq!(
            out.ciphertext,
            hex_decode("207eb20a16c926f65f0c2b87b706029c36095086241692403b6adb73770e2402c6")
        );
        assert_eq!(
            out.sha256_hex,
            "59ef2b583b65f0a57ce67cbefab1529ae98f9444626f422d4e62eb7eb2730de0"
        );
    }

    #[test]
    fn ciphertext_is_plaintext_plus_the_16_byte_tag() {
        let key = [7u8; 32];
        let iv = [9u8; 12];
        for len in [0usize, 1, 15, 16, 17, 1024] {
            let plaintext = vec![0xabu8; len];
            let out = encrypt_file_bytes_with_key(&plaintext, &key, &iv);
            assert_eq!(out.ciphertext.len(), len + 16, "len {len}");
        }
    }

    #[test]
    fn ciphertext_decrypts_back_and_the_sha256_covers_it() {
        use aes_gcm::aead::Aead;
        let key = [3u8; 32];
        let iv = [5u8; 12];
        let plaintext = b"a voice note worth keeping";
        let out = encrypt_file_bytes_with_key(plaintext, &key, &iv);

        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
        let back = cipher.decrypt(Nonce::from_slice(&iv), out.ciphertext.as_slice());
        assert_eq!(back.expect("round trip"), plaintext.to_vec());
        assert_eq!(out.sha256_hex, sha256_hex(&out.ciphertext));
        assert_eq!(out.sha256_hex.len(), 64);
    }

    #[test]
    fn fresh_key_and_iv_per_file() {
        let a = encrypt_file_bytes(b"same bytes");
        let b = encrypt_file_bytes(b"same bytes");
        assert_ne!(a.key_hex, b.key_hex);
        assert_ne!(a.iv_hex, b.iv_hex);
        assert_ne!(a.ciphertext, b.ciphertext);
        assert_eq!(a.key_hex.len(), 64);
        assert_eq!(a.iv_hex.len(), 24);
        assert!(a
            .key_hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn hex_decode(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
