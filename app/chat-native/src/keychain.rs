//! The key of an account, in the keychain of the system: the macOS Keychain, the
//! Windows Credential Manager or the Linux Secret Service. Nowhere else: without a
//! keychain there is an error and no file (SEC-001).
use std::fmt;

use keyring::{Entry, Error};
use nostr::{Keys, PublicKey};
use zeroize::Zeroizing;

const SERVICE: &str = "ai.phantomyard.chat";

pub struct Account {
    pub keys: Keys,
    /// The 12 words, if the account was made with them (SGN-013).
    pub words: Option<Zeroizing<String>>,
}

/// Holds nothing of what was stored: it can end up in a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainError {
    /// There is none, it is locked, or it did not keep what it was given.
    Unusable,
    /// What is in it is no key, or that of another account.
    Damaged,
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unusable => "the keychain of this computer cannot be used",
            Self::Damaged => "the key in the keychain of this computer is damaged",
        })
    }
}

impl std::error::Error for KeychainError {}

fn entry(account: &PublicKey) -> Result<Entry, KeychainError> {
    Entry::new(SERVICE, &account.to_hex()).map_err(|_| KeychainError::Unusable)
}

fn stored(entry: &Entry) -> Result<Option<Zeroizing<String>>, KeychainError> {
    match entry.get_password() {
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(Error::NoEntry) => Ok(None),
        Err(Error::BadEncoding(bytes)) => {
            drop(Zeroizing::new(bytes));
            Err(KeychainError::Damaged)
        }
        Err(_) => Err(KeychainError::Unusable),
    }
}

/// Only after this went well is the account really there.
pub fn save(account: &Account) -> Result<(), KeychainError> {
    let mut text = Zeroizing::new(account.keys.secret_key().to_secret_hex());
    if let Some(words) = &account.words {
        text = Zeroizing::new(format!("{} {}", *text, **words));
    }
    let entry = entry(&account.keys.public_key())?;
    let written = entry.set_password(&text);
    written.map_err(|_| KeychainError::Unusable)?;
    // Some keychains take what they cannot keep.
    if stored(&entry)? != Some(text) {
        return Err(KeychainError::Unusable);
    }
    Ok(())
}

/// `None` if this account is not on this computer.
pub fn read(account: &PublicKey) -> Result<Option<Account>, KeychainError> {
    let Some(text) = stored(&entry(account)?)? else {
        return Ok(None);
    };
    let (key, words) = match text.split_once(' ') {
        Some((key, words)) => (key, Some(Zeroizing::new(words.to_owned()))),
        None => (&**text, None),
    };
    let keys = Keys::parse(key).map_err(|_| KeychainError::Damaged)?;
    if keys.public_key() != *account {
        return Err(KeychainError::Damaged);
    }
    Ok(Some(Account { keys, words }))
}

/// It is no error if there is nothing to remove.
pub fn remove(account: &PublicKey) -> Result<(), KeychainError> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(_) => Err(KeychainError::Unusable),
    }
}

#[cfg(test)]
pub(crate) mod tests;
