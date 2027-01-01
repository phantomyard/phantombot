//! When there is a connection to which relay, and what a person sees of it.
use std::collections::BTreeSet;

use phantomyard_chat_protocol::relay::Connection;

use crate::relays::{Packet, Relay, Relays};
use crate::{Change, Outside};

/// The time between two connections that start.
const APART: u64 = 333;
/// How long making a connection may take.
const OPENING: u64 = 10_000;
/// How often a relay is asked what is new, and how long it has to answer.
pub(crate) const POLL: u64 = 15_000;
/// The wait after so many failures in a row.
const WAITS: [u64; 10] = [
    0, 1_000, 3_000, 10_000, 10_000, 10_000, 60_000, 120_000, 300_000, 900_000,
];
/// From this many failures on, a relay is put aside.
const ASIDE: u32 = 6;
const MOST_ASIDE: usize = 3;
/// The longest wait of a relay that is put aside while there is no connection.
const ALONE: u64 = 60_000;
/// A connection that ends sooner is one more failure.
const SUCCESS: u64 = 30_000;
/// When no relay has said anything for so long, failures are the network's.
const SILENCE: u64 = 20_000;
/// How long the connections stay when the app is left, and how long it looks for
/// new messages in the background at the most.
const LEAVE: u64 = 60_000;
const LOOK: u64 = 20_000;
/// The first and the longest time between two such looks.
const PAUSES: (u64, u64) = (10_000, 100_000);
/// A shorter interruption is not shown.
const SHORT: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Link {
    Closed,
    Opening,
    Open(Connection),
}

/// What the search box says about the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// Nothing: a relay works.
    Fine,
    /// The first look after opening the app is not finished.
    Syncing,
    Reconnecting,
    /// The device has no network.
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayState {
    NotConnected,
    Connecting,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRow {
    pub url: String,
    pub state: RelayState,
    /// How long its last answer took, once there is one.
    pub answer_ms: Option<u64>,
}

/// The app is not on screen.
#[derive(Clone, Copy)]
pub(crate) struct Hidden {
    /// May there be connections, and until when that stays so.
    open: bool,
    until: u64,
    /// Only to look, so close as soon as that is done.
    looking: bool,
    pause: u64,
}

/// The name of a relay for the log. An address can hold more than that.
pub(crate) fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or_default();
    rest.rsplit('@').next().unwrap_or_default()
}

impl Relays {
    /// The relays without a connection, and when to try each.
    fn attempts(&self) -> Vec<(u64, &String)> {
        if !self.online || self.hidden.is_some_and(|hidden| !hidden.open) {
            return Vec::new();
        }
        let alone = !self.relays.values().any(|relay| relay.is_open());
        let mut aside = 0;
        let closed = self.relays.iter().filter(|(_, r)| r.link == Link::Closed);
        let attempt = closed.map(|(url, relay)| {
            let mut wait = WAITS[WAITS.len().min(relay.failures as usize + 1) - 1];
            if relay.failures >= ASIDE {
                aside += 1;
                if aside > MOST_ASIDE {
                    wait = WAITS[ASIDE as usize - 1];
                } else if alone {
                    wait = wait.min(ALONE);
                }
            }
            ((relay.since + wait).max(self.next_open), url)
        });
        attempt.collect()
    }

    /// When [`Self::connect`] has something to do.
    pub(crate) fn next_connection(&self) -> Option<u64> {
        let opening = self.relays.values().filter(|r| r.link == Link::Opening);
        let unsaid = self
            .broken_since
            .filter(|_| self.shown != self.network_state());
        let attempts = self.attempts().into_iter().map(|(at, _)| at);
        attempts
            .chain(opening.map(|relay| relay.since + OPENING))
            .chain(self.hidden.map(|hidden| hidden.until))
            .chain(unsaid.map(|since| since + SHORT))
            .min()
    }

    pub(crate) fn connect(&mut self, now: u64, out: &mut Outside) {
        let sends = self.packets.values().any(Packet::is_from_person);
        match &mut self.hidden {
            Some(hidden) if hidden.until > now => {}
            Some(hidden) if !hidden.open || sends => {
                hidden.open = true;
                hidden.looking = true;
                hidden.until = now + LOOK;
            }
            Some(_) => self.hide(now, out),
            None => {}
        }
        let late = |relay: &Relay| relay.link == Link::Opening && relay.since + OPENING <= now;
        let late = self.relays.iter().filter(|(_, relay)| late(relay));
        for url in late.map(|(url, _)| url.clone()).collect::<Vec<_>>() {
            out.sockets.close(&url);
            self.lost(&url, "no connection in time", now);
        }
        let next = self.attempts().into_iter().min();
        let next = next
            .filter(|(at, _)| *at <= now)
            .map(|(_, url)| url.clone());
        if let Some((url, relay)) = next.and_then(|url| {
            let relay = self.relays.get_mut(&url)?;
            Some((url, relay))
        }) {
            relay.link = Link::Opening;
            relay.since = now;
            self.next_open = now + APART;
            out.sockets.open(&url);
        }
    }

    /// An attempt or a connection has ended, and not because we wanted it.
    pub(crate) fn lost(&mut self, url: &str, why: &'static str, now: u64) {
        let relay = self.relays.get_mut(url);
        let Some(relay) = relay.filter(|relay| relay.link != Link::Closed) else {
            return;
        };
        if relay.is_open() && relay.since + SUCCESS <= now {
            relay.failures = 0;
        }
        relay.unplug(now);
        relay.failures += 1;
        let failures = relay.failures;

        let relays = || self.relays.values();
        let failed = |relay: &&Relay| {
            relay.link == Link::Closed && relay.failures > 0 && relay.since + 10_000 >= now
        };
        let silent = relays().all(|relay| relay.heard_at + SILENCE <= now);
        if silent && relays().filter(failed).count() >= 3 {
            if !std::mem::replace(&mut self.outage, true) {
                self.log("all relays fail, so it must be the network".into());
            }
            for relay in self.relays.values_mut() {
                relay.failures = relay.failures.min(ASIDE - 1);
            }
        }
        // Each wait once.
        let wait = WAITS.get(failures as usize).map(|ms| ms / 1000);
        match wait.filter(|_| !self.outage) {
            Some(wait) if failures == 1 || failures >= ASIDE => self.log(format!(
                "{}: {why}, attempt {failures} failed, next in {wait} s or less",
                host(url)
            )),
            _ => {}
        }
    }

    /// The first answer on a new connection.
    pub(crate) fn works(&mut self, url: &str, now: u64) {
        let Some(relay) = self.relays.get(url) else {
            return;
        };
        let (attempt, ms) = (relay.failures + 1, now - relay.asked_at);
        let line = format!("{}: attempt {attempt} works, answer in {ms} ms", host(url));
        self.log(line);
        if let Some(woke_at) = self.woke_at[0].take() {
            let ms = now - woke_at;
            self.log(format!("first connection {ms} ms after waking up"));
        }
        if std::mem::take(&mut self.outage) {
            self.clean_record();
        }
    }

    /// Every relay without a connection may be tried at once.
    fn clean_record(&mut self) {
        for relay in self.relays.values_mut() {
            if relay.link == Link::Closed {
                relay.failures = 0;
                relay.since = 0;
            }
        }
    }

    /// Closes everything on purpose, so it is nobody's failure.
    fn close_all(&mut self, now: u64, out: &mut Outside) {
        for (url, relay) in &mut self.relays {
            if relay.link == Link::Closed {
                continue;
            }
            out.sockets.close(url);
            if relay.is_open() {
                relay.failures = 0;
            }
            relay.unplug(now);
        }
    }

    /// Connections from before a sleep or on another network look fine and are not.
    fn replace_all(&mut self, now: u64, out: &mut Outside) {
        self.close_all(now, out);
        self.clean_record();
        self.outage = false;
        self.synced = false;
    }

    pub(crate) fn network(&mut self, online: bool, now: u64, out: &mut Outside) {
        self.log(format!("network: {online}"));
        self.online = online;
        if online {
            self.replace_all(now, out);
        }
    }

    pub(crate) fn woke(&mut self, now: u64, out: &mut Outside) {
        self.log("woke up".into());
        self.woke_at = [Some(now); 2];
        self.replace_all(now, out);
    }

    pub(crate) fn visible(&mut self, visible: bool, now: u64) {
        if !visible {
            self.hidden.get_or_insert(Hidden {
                open: true,
                until: now + LEAVE,
                looking: false,
                pause: PAUSES.0,
            });
        } else if let Some(hidden) = self.hidden.take() {
            self.synced &= hidden.open;
            self.clean_record();
        }
    }

    /// Closes the connections, whatever still waits.
    pub(crate) fn sleep(&mut self, now: u64, out: &mut Outside) {
        self.visible(false, now);
        if self.hidden.is_some_and(|hidden| hidden.open) {
            self.hide(now, out);
        }
    }

    /// Until the next look.
    fn hide(&mut self, now: u64, out: &mut Outside) {
        if let Some(hidden) = &mut self.hidden {
            hidden.open = false;
            hidden.until = now + hidden.pause;
            hidden.pause = (hidden.pause * 2).min(PAUSES.1);
        }
        self.close_all(now, out);
    }

    /// A person sends something, perhaps in the background.
    pub(crate) fn open_to_send(&mut self, now: u64) {
        if let Some(hidden) = &mut self.hidden {
            hidden.looking |= !hidden.open;
            hidden.open = true;
            hidden.until = hidden.until.max(now + LOOK);
        }
    }

    fn network_state(&self) -> Network {
        if self.relays.values().any(|relay| relay.is_open()) {
            if self.synced {
                Network::Fine
            } else {
                Network::Syncing
            }
        } else if self.online {
            Network::Reconnecting
        } else {
            Network::Waiting
        }
    }

    /// After everything that happens: goes on with what was waiting for it.
    pub(crate) fn settle(&mut self, in_hand: &BTreeSet<String>, now: u64, out: &mut Outside) {
        self.count_losses();
        self.go_on_looking(in_hand, now, out);
        if let Some(hidden) = &mut self.hidden {
            let done = |relay: &Relay| match relay.link {
                Link::Open(_) => relay.looked && relay.check_at.is_none(),
                Link::Opening => false,
                Link::Closed => relay.failures > 0,
            };
            let looked = self.relays.values().any(|relay| relay.looked);
            let all = self.relays.values().all(done);
            let holds = self.packets.values().any(Packet::holds);
            if hidden.open && hidden.looking && looked && all && !holds {
                hidden.until = now;
            }
            // Nobody sees it.
            self.broken_since = None;
            return;
        }
        let state = self.network_state();
        if state == Network::Fine {
            self.broken_since = None;
        } else if *self.broken_since.get_or_insert(now) + SHORT > now {
            return;
        }
        if std::mem::replace(&mut self.shown, state) != state {
            self.changes.push(Change::Network(state));
        }
    }

    pub(crate) fn rows(&self) -> Change {
        let row = |(url, relay): (&String, &Relay)| {
            let state = match relay.link {
                Link::Closed => RelayState::NotConnected,
                Link::Opening => RelayState::Connecting,
                Link::Open(_) => RelayState::Connected,
            };
            RelayRow {
                url: url.clone(),
                state,
                answer_ms: relay.answer_ms,
            }
        };
        Change::Relays(self.relays.iter().map(row).collect())
    }
}
