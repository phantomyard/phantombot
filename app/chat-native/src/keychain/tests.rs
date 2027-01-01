//! With a keychain in memory. Every test starts with [`fake`], so none can reach the
//! real one.
use std::any::Any;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, Once};

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};
use nostr::SecretKey;

use super::*;

static KEPT: LazyLock<Mutex<HashMap<String, Vec<u8>>>> = LazyLock::new(Mutex::default);

struct Fake;
/// The user name of an entry decides how it behaves: see [`BROKEN`] and [`FORGETS`].
struct FakeEntry(String);

/// The accounts for which the keychain cannot be used, or forgets what it gets.
pub(crate) const BROKEN: u8 = 101;
const FORGETS: u8 = 102;

impl CredentialBuilderApi for Fake {
    fn build(
        &self,
        _: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        assert_eq!(service, "ai.phantomyard.chat");
        Ok(Box::new(FakeEntry(user.into())))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl FakeEntry {
    fn usable(&self) -> keyring::Result<()> {
        if self.0 == account(BROKEN).keys.public_key().to_hex() {
            return Err(Error::NoStorageAccess("locked".into()));
        }
        Ok(())
    }
}

impl CredentialApi for FakeEntry {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        self.usable()?;
        if self.0 != account(FORGETS).keys.public_key().to_hex() {
            KEPT.lock().unwrap().insert(self.0.clone(), secret.into());
        }
        Ok(())
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.usable()?;
        let kept = KEPT.lock().unwrap();
        kept.get(&self.0).cloned().ok_or(Error::NoEntry)
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        self.usable()?;
        let gone = KEPT.lock().unwrap().remove(&self.0);
        gone.map(|_| ()).ok_or(Error::NoEntry)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) fn fake() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| keyring::set_default_credential_builder(Box::new(Fake)));
}

const WORDS: &str = "one two three four five six seven eight nine ten eleven twelve";

pub(crate) fn account(number: u8) -> Account {
    let keys = Keys::new(SecretKey::from_slice(&[number; 32]).unwrap());
    Account { keys, words: None }
}

#[test]
fn sec_002_accounts_are_kept_apart() {
    fake();
    let [mut one, two] = [1, 2].map(account);
    one.words = Some(Zeroizing::new(WORDS.into()));
    let ids = [&one, &two].map(|account| account.keys.public_key());
    assert!(read(&ids[0]).unwrap().is_none());
    save(&one).unwrap();
    save(&two).unwrap();
    let back = read(&ids[0]).unwrap().unwrap();
    assert_eq!(back.keys, one.keys);
    assert_eq!(**back.words.as_ref().unwrap(), WORDS);
    // SGN-013: an account made from a key has no words.
    let back = read(&ids[1]).unwrap().unwrap();
    assert_eq!(back.keys, two.keys);
    assert!(back.words.is_none());

    remove(&ids[0]).unwrap();
    remove(&ids[0]).unwrap();
    assert!(read(&ids[0]).unwrap().is_none());
    assert!(read(&ids[1]).unwrap().is_some());
}

#[test]
fn sec_001_without_a_keychain_there_is_an_error() {
    fake();
    for number in [BROKEN, FORGETS] {
        assert_eq!(save(&account(number)), Err(KeychainError::Unusable));
    }
    let id = account(BROKEN).keys.public_key();
    assert_eq!(read(&id).err(), Some(KeychainError::Unusable));
    assert_eq!(remove(&id), Err(KeychainError::Unusable));
}

/// SEC-024: and the error says nothing about what was found.
#[test]
fn sec_024_a_damaged_key_is_an_error_without_the_key() {
    fake();
    let wrong = account(4).keys.secret_key().to_secret_hex();
    let id = account(3).keys.public_key();
    for damaged in [b"".as_slice(), b"no key", b"\xff\xfe", wrong.as_bytes()] {
        KEPT.lock().unwrap().insert(id.to_hex(), damaged.into());
        let error = read(&id).err().unwrap();
        assert_eq!(error, KeychainError::Damaged);
        let text = format!("{error} {error:?}");
        assert_eq!(
            text,
            "the key in the keychain of this computer is damaged Damaged"
        );
    }
}
