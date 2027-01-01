//! Takes an account off this computer: log out, delete account and reset.
use std::fs::remove_file;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::Duration;

use nostr::PublicKey;

use crate::{keychain, Running};

/// So long it may take to close everything.
const LIMIT: Duration = Duration::from_secs(5);

/// Closes `running` and removes its `file`; for log out and delete account also the key
/// of `account`, which stays for a reset (DEL-100 to DEL-103, SYN-048). Returns what did
/// not work, for the log: the app starts again in any case, and then calls this once more
/// before it opens the file.
pub fn wipe(running: Option<Running>, file: &Path, account: Option<&PublicKey>) -> Vec<String> {
    wipe_within(LIMIT, running, file, account)
}

fn wipe_within(
    limit: Duration,
    running: Option<Running>,
    file: &Path,
    account: Option<&PublicKey>,
) -> Vec<String> {
    let mut failed = Vec::new();
    let (closed, done) = channel::<()>();
    // Another window can hold the file up, and then closing takes as long as that.
    std::thread::spawn(move || {
        drop(running);
        drop(closed);
    });
    if done.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
        failed.push("the store did not close in time".into());
    }
    // The file, and what SQLite keeps next to it.
    for end in ["", "-wal", "-shm", "-journal"] {
        let mut path = file.as_os_str().to_owned();
        path.push(end);
        match remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                failed.push(format!("a file was not removed: {}", error.kind()));
            }
            _ => {}
        }
    }
    if let Some(Err(error)) = account.map(keychain::remove) {
        failed.push(error.to_string());
    }
    failed
}

#[cfg(test)]
mod tests;
