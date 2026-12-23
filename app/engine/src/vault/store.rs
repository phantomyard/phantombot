//! The on-disk vault (`lib/vault.ts`), byte for byte: `<personaDir>/vault.sqlite`,
//! one row per secret, AES-256-GCM under a key HKDF-derived from the persona's
//! nsec. Either engine reads what the other wrote.
//!
//! [`Vault::open_existing`] never creates the file; [`Vault::open_or_create`]
//! (`openVaultWithSecret`) does. Both run the same `CREATE TABLE IF NOT
//! EXISTS` and pragmas as TypeScript, so a file that has the table is left
//! exactly as it was.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};

pub const VAULT_FILE: &str = "vault.sqlite";
const VAULT_HKDF_INFO: &[u8] = b"phantombot-vault-v1";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS secrets (
  name        TEXT PRIMARY KEY,
  nonce       BLOB NOT NULL,
  ciphertext  BLOB NOT NULL,
  updated_at  TEXT NOT NULL
);
";

pub fn vault_path(persona_dir: &Path) -> PathBuf {
    persona_dir.join(VAULT_FILE)
}

/// `deriveVaultKey`: HKDF-SHA256, no salt, info = the versioned label.
pub fn derive_key(secret_key: &[u8; 32]) -> Key<Aes256Gcm> {
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(None, secret_key);
    let mut okm = Key::<Aes256Gcm>::default();
    hk.expand(VAULT_HKDF_INFO, &mut okm)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    okm
}

/// A row that would not decrypt: wrong key, or a corrupt nonce/ciphertext/tag.
#[derive(Debug)]
pub struct Undecryptable;

/// What node:crypto throws for such a row.
pub(crate) const UNDECRYPTABLE: &str = "Unsupported state or unable to authenticate data";

pub struct Vault {
    db: Connection,
    cipher: Aes256Gcm,
}

impl Vault {
    /// Opens an EXISTING `vault.sqlite` (never creates the file), with the
    /// pragmas `openVaultWithSecret` sets.
    pub fn open_existing(persona_dir: &Path, secret_key: &[u8; 32]) -> rusqlite::Result<Vault> {
        Self::open(persona_dir, secret_key, OpenFlags::empty())
    }

    /// `openVaultWithSecret`: as [`Self::open_existing`], creating
    /// `vault.sqlite` when it is missing. The persona directory exists: it
    /// holds the identity the key came from.
    pub fn open_or_create(persona_dir: &Path, secret_key: &[u8; 32]) -> rusqlite::Result<Vault> {
        Self::open(persona_dir, secret_key, OpenFlags::SQLITE_OPEN_CREATE)
    }

    fn open(
        persona_dir: &Path,
        secret_key: &[u8; 32],
        create: OpenFlags,
    ) -> rusqlite::Result<Vault> {
        let db = Connection::open_with_flags(
            vault_path(persona_dir),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | create,
        )?;
        // journal_mode returns a row; query it rather than execute.
        let _: String = db.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        db.execute_batch("PRAGMA synchronous = FULL; PRAGMA busy_timeout = 5000;")?;
        db.execute_batch(SCHEMA)?;
        let cipher = Aes256Gcm::new(&derive_key(secret_key));
        Ok(Vault { db, cipher })
    }

    /// Names, sorted by SQLite (`ORDER BY name ASC`, BINARY collation), as
    /// TypeScript lists them.
    pub fn list(&self) -> rusqlite::Result<Vec<String>> {
        let mut st = self
            .db
            .prepare("SELECT name FROM secrets ORDER BY name ASC")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    /// `get`: `Ok(None)` when absent, `Err(Undecryptable)` inside `Ok` when the
    /// row will not open.
    pub fn get(&self, name: &str) -> rusqlite::Result<Option<Result<String, Undecryptable>>> {
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT nonce, ciphertext FROM secrets WHERE name = ?",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(nonce, ct)| self.decrypt(&nonce, &ct)))
    }

    fn decrypt(&self, nonce: &[u8], ct: &[u8]) -> Result<String, Undecryptable> {
        // node:crypto takes the 12-byte nonce TypeScript writes; anything else
        // is a row TypeScript would not open either.
        if nonce.len() != 12 || ct.len() < 16 {
            return Err(Undecryptable);
        }
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: &[] })
            .map_err(|_| Undecryptable)?;
        Ok(text_decode(&plain))
    }

    /// `set`: a fresh random nonce, ciphertext||tag, `updated_at` = now in
    /// `toISOString` form.
    pub fn set(&self, name: &str, value: &str) -> rusqlite::Result<()> {
        let nonce: [u8; 12] = rand::random();
        let ct = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), value.as_bytes())
            .expect("AES-GCM encryption does not fail for in-memory input");
        self.db.execute(
            "INSERT INTO secrets (name, nonce, ciphertext, updated_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(name) DO UPDATE SET nonce = excluded.nonce, \
             ciphertext = excluded.ciphertext, updated_at = excluded.updated_at",
            params![name, &nonce[..], ct, crate::js::iso(crate::js::now_ms())],
        )?;
        Ok(())
    }

    pub fn unset(&self, name: &str) -> rusqlite::Result<()> {
        self.db
            .execute("DELETE FROM secrets WHERE name = ?", params![name])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(dir: &Path) {
        // What `openVaultWithSecret` leaves on a new persona.
        let db = Connection::open(vault_path(dir)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
    }

    #[test]
    fn hkdf_matches_the_typescript_key_schedule() {
        // deriveVaultKey(new Uint8Array(32).fill(1)) from lib/vault.ts.
        let k = derive_key(&[1u8; 32]);
        let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, super::super::testvec::KEY_OF_ONES);
    }

    #[test]
    fn round_trip_and_wrong_key() {
        let t = tempfile::tempdir().unwrap();
        fresh(t.path());
        let v = Vault::open_existing(t.path(), &[7u8; 32]).unwrap();
        v.set("B", "two").unwrap();
        v.set("A", "one").unwrap();
        v.set("A", "uno").unwrap();
        assert_eq!(v.list().unwrap(), vec!["A", "B"]);
        assert_eq!(v.get("A").unwrap().unwrap().unwrap(), "uno");
        assert!(v.get("C").unwrap().is_none());
        let other = Vault::open_existing(t.path(), &[8u8; 32]).unwrap();
        assert!(other.get("A").unwrap().unwrap().is_err());
        v.unset("A").unwrap();
        v.unset("A").unwrap();
        assert_eq!(v.list().unwrap(), vec!["B"]);
    }

    #[test]
    fn never_creates_a_vault() {
        let t = tempfile::tempdir().unwrap();
        assert!(Vault::open_existing(t.path(), &[7u8; 32]).is_err());
        assert!(!vault_path(t.path()).exists());
    }
}

/// `new TextDecoder().decode(bytes)`: UTF-8, invalid bytes to U+FFFD, and
/// one leading BOM dropped (TextDecoder's default `ignoreBOM: false`).
pub(crate) fn text_decode(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_string()
}

#[cfg(test)]
mod text_decode_tests {
    use super::text_decode;

    #[test]
    fn drops_exactly_one_leading_bom_like_text_decoder() {
        assert_eq!(text_decode(b"\xEF\xBB\xBFtoken"), "token");
        assert_eq!(text_decode(b"\xEF\xBB\xBF\xEF\xBB\xBFx"), "\u{FEFF}x");
        assert_eq!(text_decode(b"a\xEF\xBB\xBFb"), "a\u{FEFF}b");
        assert_eq!(text_decode(b"\xFFok"), "\u{FFFD}ok");
    }
}
