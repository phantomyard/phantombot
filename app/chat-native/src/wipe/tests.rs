//! With the keychain in memory, and without any relay.
use std::sync::mpsc::Receiver;
use std::time::Instant;

use nostr::Keys;
use phantomyard_chat_core::{Change, Command, Input};
use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::keychain::tests::{account, fake, BROKEN};

/// An account with a contact, a chat and a message that waits.
fn used(number: u8, folder: &TempDir) -> (Running, Receiver<Change>, Keys) {
    fake();
    let account = account(number);
    if number != BROKEN {
        keychain::save(&account).unwrap();
    }
    let file = folder.path().join("account.sqlite");
    let (show, shown) = channel();
    let show = move |change| _ = show.send(change);
    // Nobody listens there.
    let (relays, list) = (["wss://127.0.0.1:1"], "http://127.0.0.1:1");
    let keys = account.keys;
    let running = Running::start(&file, keys.clone(), &relays, list, show).unwrap();
    let friend = Keys::parse(&"42".repeat(32)).unwrap().public_key().to_hex();
    running.tell(Input::Command(Command::AddContact {
        address: friend.clone(),
        name: "private".into(),
        role: None,
        muted: false,
    }));
    running.tell(Input::Command(Command::Send {
        chat: friend,
        text: "private".into(),
        reply_to: None,
    }));
    let row = |change: &Change| matches!(change, Change::Chat(chat) if chat.last.is_some());
    assert!(shown.iter().any(|change| row(&change)));
    (running, shown, keys)
}

fn files(folder: &TempDir) -> usize {
    std::fs::read_dir(folder.path()).unwrap().count()
}

#[test]
fn del_101_syn_048_log_out_leaves_nothing_behind() {
    let folder = tempfile::tempdir().unwrap();
    let (running, shown, keys) = used(31, &folder);
    assert!(files(&folder) > 0);
    let file = folder.path().join("account.sqlite");
    // What is still being written comes too late.
    for _ in 0..50 {
        running.tell(Input::Command(Command::ShowActivity(false)));
    }
    let failed = wipe(Some(running), &file, Some(&keys.public_key()));
    assert_eq!(failed, [""; 0]);
    assert_eq!(files(&folder), 0);
    assert!(keychain::read(&keys.public_key()).unwrap().is_none());
    // Nothing of the old account can show any more.
    while shown.try_recv().is_ok() {}
    assert!(shown.recv().is_err());
}

#[test]
fn del_102_a_reset_keeps_the_key() {
    let folder = tempfile::tempdir().unwrap();
    let (running, _shown, keys) = used(32, &folder);
    let file = folder.path().join("account.sqlite");
    assert_eq!(wipe(Some(running), &file, None), [""; 0]);
    assert_eq!(files(&folder), 0);
    assert!(keychain::read(&keys.public_key()).unwrap().is_some());
    // And once more after the restart does no harm.
    assert_eq!(wipe(None, &file, None), [""; 0]);
}

/// Another window holds the file, and does not let go of it.
#[test]
fn del_100_a_wipe_ends_in_time_while_the_store_is_blocked() {
    let folder = tempfile::tempdir().unwrap();
    let (running, _shown, keys) = used(33, &folder);
    let file = folder.path().join("account.sqlite");
    let other = Connection::open(&file).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    running.tell(Input::Command(Command::ShowActivity(false)));
    let (limit, before) = (Duration::from_millis(300), Instant::now());
    let failed = wipe_within(limit, Some(running), &file, Some(&keys.public_key()));
    assert!(before.elapsed() < Duration::from_secs(3));
    assert_eq!(failed[0], "the store did not close in time");
    assert!(keychain::read(&keys.public_key()).unwrap().is_none());
    // Windows does not remove a file that is open. The next start does.
    drop(other);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(wipe(None, &file, Some(&keys.public_key())), [""; 0]);
    assert_eq!(files(&folder), 0);
}

#[test]
fn del_103_one_step_that_fails_does_not_stop_the_others() {
    // The keychain is locked.
    let folder = tempfile::tempdir().unwrap();
    let (running, _shown, keys) = used(BROKEN, &folder);
    let file = folder.path().join("account.sqlite");
    let failed = wipe(Some(running), &file, Some(&keys.public_key()));
    assert_eq!(failed.len(), 1);
    assert_eq!(files(&folder), 0);
    // A file cannot be removed.
    let (running, _shown, keys) = used(34, &folder);
    drop(running);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    std::fs::write(folder.path().join("account.sqlite-wal"), "private").unwrap();
    let failed = wipe(None, &file, Some(&keys.public_key()));
    assert_eq!(failed.len(), 1);
    assert_eq!(files(&folder), 1);
    assert!(keychain::read(&keys.public_key()).unwrap().is_none());
}
