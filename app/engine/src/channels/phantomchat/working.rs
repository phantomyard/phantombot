//! The dots of a background run: while a scheduled fire bound to a group works,
//! its members see this phantom typing there, by name, as in a chat turn.
//!
//! The run is a process of its own, so it cannot use the listener's connections.
//! It keeps one per relay for as long as it works: a run can take an hour, and
//! the stop must not overtake the last tick. Nothing here can fail or hold up
//! the run. A run that is killed stops ticking, and the app drops the dots.
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use futures_util::future::join_all;
use nostr::{Keys, PublicKey};
use tokio::sync::watch;

use super::control_link::{block_on, load_channel};
use super::crypto::typing_event;
use super::group_control::load_membership;
use super::relay_session::{self, RelaySession};
use crate::engine_scope::inherit_scope;

/// The app drops dots it has not heard about for 6 seconds.
const TICK_EVERY: Duration = Duration::from_secs(3);
/// A relay that does not take them is tried less and less often.
const RETRY_AT_MOST: Duration = Duration::from_secs(60);
/// How long the end of a run waits at most for one relay to confirm its stop.
/// Only a run whose relays are all silent comes near it.
const STOP_WAIT: Duration = Duration::from_millis(1_500);

/// The dots show until this is dropped.
#[must_use]
pub struct Working {
    stop: watch::Sender<bool>,
    ended: mpsc::Receiver<()>,
}

impl Drop for Working {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let _ = self.ended.recv_timeout(STOP_WAIT);
    }
}

/// `None` when this phantom has no PhantomChat or `group` is not a group.
pub fn show(persona_dir: &Path, group: &str) -> Option<Working> {
    let group = crate::tasks::tick_entry::group_id(group)?.to_owned();
    let (keys, relays) = load_channel(persona_dir)?;
    let dots = Dots {
        dir: persona_dir.to_owned(),
        group,
        keys,
        every: TICK_EVERY,
    };
    Some(dots.start(relays))
}

struct Dots {
    dir: PathBuf,
    group: String,
    keys: Keys,
    every: Duration,
}

impl Dots {
    fn start(self, relays: Vec<String>) -> Working {
        let (stop, stopped) = watch::channel(false);
        let (done, ended) = mpsc::channel();
        std::thread::spawn(inherit_scope(move || {
            // The first confirmation ends the wait, and so does the last failure,
            // which drops `done`. The other relays go on in the background.
            let _ = block_on(join_all(
                relays
                    .iter()
                    .map(|url| self.on(url, stopped.clone(), &done)),
            ));
            drop(done);
        }));
        Working { stop, ended }
    }

    /// Read at every tick: someone added sees the dots, someone removed does
    /// not, and a phantom that was removed itself shows none.
    fn readers(&self) -> Vec<PublicKey> {
        let state = load_membership(&self.dir, &self.group).ok().flatten();
        let mut readers = Vec::new();
        for member in state.unwrap_or_default().live_members() {
            match PublicKey::from_hex(member) {
                Ok(key) if key != self.keys.public_key() && !readers.contains(&key) => {
                    readers.push(key)
                }
                _ => {}
            }
        }
        readers
    }

    /// Ticks until the run ends, which breaks off whatever this relay is doing: a
    /// connection being made, or an answer that may never come. The stop then goes
    /// behind the last tick, on the connection that carried it. Without an open
    /// connection there is no stop, and the app drops the dots by itself.
    async fn on(&self, url: &str, mut stopped: watch::Receiver<bool>, done: &mpsc::Sender<()>) {
        let mut relay = None;
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stop| *stop) => {}
            _ = self.keep_ticking(url, &mut relay) => {}
        }
        // Confirmed, not just written: a relay may drop an event it has not
        // handled yet when the connection closes behind it.
        if let Some(relay) = &mut relay {
            if self.publish(relay, "stop").await.is_ok() {
                let _ = done.send(());
            }
        }
    }

    async fn keep_ticking(&self, url: &str, relay: &mut Option<RelaySession>) {
        let mut wait = self.every;
        loop {
            wait = match self.tick(url, relay).await {
                Ok(()) => self.every,
                Err(_) => {
                    *relay = None;
                    (wait * 2).min(RETRY_AT_MOST)
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    async fn tick(&self, url: &str, relay: &mut Option<RelaySession>) -> relay_session::Result<()> {
        if let Some(open) = relay {
            if self.publish(open, "").await.is_ok() {
                return Ok(());
            }
            // Most likely closed by the relay since the last tick.
        }
        *relay = None;
        let open = relay.insert(RelaySession::connect(url, self.keys.clone()).await?);
        self.publish(open, "").await
    }

    async fn publish(&self, relay: &mut RelaySession, marker: &str) -> relay_session::Result<()> {
        let readers = self.readers();
        if readers.is_empty() {
            return Ok(());
        }
        let now = crate::js::now_ms() as u64;
        let event = typing_event(&self.keys, Some(&self.group), &readers, marker, now)
            .map_err(|_| relay_session::Error::InvalidRequest)?;
        relay.publish(&event).await
    }
}

#[cfg(test)]
mod tests;
