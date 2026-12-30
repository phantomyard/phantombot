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
/// How long the end of a run waits for its stop to go out.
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
            let _ = block_on(join_all(
                relays.iter().map(|url| self.on(url, stopped.clone())),
            ));
            let _ = done.send(());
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

    async fn on(&self, url: &str, mut stopped: watch::Receiver<bool>) {
        let mut relay = None;
        let mut wait = self.every;
        while !*stopped.borrow() {
            wait = match self.tick(url, &mut relay, &stopped).await {
                Ok(()) => self.every,
                Err(_) => {
                    relay = None;
                    (wait * 2).min(RETRY_AT_MOST)
                }
            };
            let _ = tokio::time::timeout(wait, stopped.wait_for(|stop| *stop)).await;
        }
        // Only where dots may be showing, and behind them on the same connection.
        if let Some(relay) = &mut relay {
            let _ = self.send(relay, "stop", || true).await;
        }
    }

    async fn tick(
        &self,
        url: &str,
        relay: &mut Option<RelaySession>,
        stopped: &watch::Receiver<bool>,
    ) -> relay_session::Result<()> {
        let running = || !*stopped.borrow();
        if let Some(open) = relay {
            if self.send(open, "", running).await.is_ok() || !running() {
                return Ok(());
            }
            // Most likely closed by the relay since the last tick.
        }
        *relay = None;
        let open = relay.insert(RelaySession::connect(url, self.keys.clone()).await?);
        match self.send(open, "", running).await {
            // Kept open for the stop: an earlier connection may have ticked.
            Err(_) if !running() => Ok(()),
            sent => sent,
        }
    }

    async fn send(
        &self,
        relay: &mut RelaySession,
        marker: &str,
        allowed: impl Fn() -> bool,
    ) -> relay_session::Result<()> {
        let readers = self.readers();
        if readers.is_empty() {
            return Ok(());
        }
        let now = crate::js::now_ms() as u64;
        let event = typing_event(&self.keys, Some(&self.group), &readers, marker, now)
            .map_err(|_| relay_session::Error::InvalidRequest)?;
        relay.publish_when(&event, allowed).await
    }
}

#[cfg(test)]
mod tests;
