//! Bounded outbound fan-out. A send returns on the first ACK while the owned
//! task finishes redundancy and relay-specific storage verification. Read-side
//! warm sessions, catch-up, P2P receipts and fresh-wrap retries live above this
//! primitive. Dropping/closing the pool cancels every owned network operation.
use super::relay_health::{RelayHealthTracker, RelayRecovery, RelayReport, PUBLISH_CONFIRM_QUORUM};
use super::relay_session::{Error, Incoming, RelaySession};
use futures_util::future::join_all;
use nostr::{Event, Filter, Keys, RelayUrl};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{sleep, timeout, Instant},
};

const MAX_RELAYS: usize = 32;
const MAX_INFLIGHT: usize = 32;

#[derive(Clone, Copy)]
pub struct ReadbackTiming {
    pub settle: Duration,
    pub timeout: Duration,
}
impl Default for ReadbackTiming {
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(750),
            timeout: Duration::from_secs(5),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct DeliveryReport {
    pub event_id: String,
    pub accepted: Vec<String>,
    /// None for ephemeral events, which relays must not store.
    pub confirmed: Option<Vec<String>>,
    pub missing: Vec<String>,
}
impl DeliveryReport {
    pub fn meets_quorum(&self) -> bool {
        self.confirmed
            .as_ref()
            .is_some_and(|relays| relays.len() >= PUBLISH_CONFIRM_QUORUM)
    }
}
struct State {
    health: RelayHealthTracker,
    recovery: RelayRecovery,
}

pub struct OutboundRelayPool {
    keys: Keys,
    state: Arc<Mutex<State>>,
    jobs: JoinSet<DeliveryReport>,
    timing: ReadbackTiming,
    closed: bool,
}
impl OutboundRelayPool {
    pub fn new(relays: Vec<String>, keys: Keys, timing: ReadbackTiming) -> Result<Self, Error> {
        if relays.len() > MAX_RELAYS || timing.timeout.is_zero() {
            return Err(Error::InvalidRequest);
        }
        let mut urls = Vec::new();
        for relay in relays {
            let url = RelayUrl::parse(&relay).map_err(|_| Error::InvalidRequest)?;
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        Ok(Self {
            keys,
            state: Arc::new(Mutex::new(State {
                health: RelayHealthTracker::new(
                    urls.into_iter().map(|url| url.to_string()).collect(),
                ),
                recovery: RelayRecovery::default(),
            })),
            jobs: JoinSet::new(),
            timing,
            closed: false,
        })
    }

    /// Empty/all-failed targets return false. Success means ACKNOWLEDGED only;
    /// flush reports storage separately, with a two-copy confirmation quorum.
    /// Busy callers must drain rather than grow the background queue forever.
    pub async fn publish(&mut self, event: Event) -> Result<bool, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        event.verify().map_err(|_| Error::InvalidRequest)?;
        if self.jobs.len() >= MAX_INFLIGHT {
            return Err(Error::BufferFull);
        }
        let targets = self
            .state
            .lock()
            .expect("pool state")
            .health
            .publish_targets(now());
        if targets.is_empty() {
            return Ok(false);
        }
        let (ack_tx, mut ack_rx) = mpsc::channel(targets.len());
        let state = self.state.clone();
        let keys = self.keys.clone();
        let timing = self.timing;
        self.jobs.spawn(async move {
            let outcomes = join_all(targets.into_iter().map(|relay| {
                let event = event.clone();
                let keys = keys.clone();
                let tx = ack_tx.clone();
                let state = state.clone();
                async move {
                    let start = Instant::now();
                    let mut session = RelaySession::connect(&relay, keys).await.ok();
                    let accepted = match session.as_mut() {
                        Some(session) => session.publish(&event).await.is_ok(),
                        None => false,
                    };
                    state.lock().expect("pool state").health.record_accept(
                        &relay,
                        start.elapsed().as_secs_f64() * 1000.0,
                        accepted,
                        now(),
                        jitter(),
                    );
                    let _ = tx.send(accepted).await;
                    (relay, session, accepted)
                }
            }))
            .await;
            drop(ack_tx);
            let ephemeral = (20000..30000).contains(&event.kind.as_u16());
            if !ephemeral {
                sleep(timing.settle).await;
            }
            // Wait until ALL publishes settle before measuring storage. A slow
            // ACK must never be scored as a silent drop because of a fast peer.
            let checked = join_all(outcomes.into_iter().map(|(relay, mut session, accepted)| {
                let event = &event;
                let state = state.clone();
                async move {
                    let found = if ephemeral {
                        false
                    } else {
                        match session.as_mut() {
                            Some(session) => read_back(session, event, timing.timeout).await,
                            None => false,
                        }
                    };
                    if !ephemeral {
                        let mut state = state.lock().expect("pool state");
                        state.health.record(&relay, found, now(), jitter());
                        if found {
                            state.recovery.confirmed(&relay, &event.id.to_hex());
                        }
                    }
                    if let Some(session) = session.as_mut() {
                        session.close().await;
                    }
                    (relay, accepted, found)
                }
            }))
            .await;
            let mut report = DeliveryReport {
                event_id: event.id.to_hex(),
                accepted: Vec::new(),
                confirmed: (!ephemeral).then(Vec::new),
                missing: Vec::new(),
            };
            for (relay, accepted, found) in checked {
                if accepted {
                    report.accepted.push(relay.clone());
                }
                if !ephemeral {
                    if found {
                        report.confirmed.as_mut().expect("storable").push(relay);
                    } else {
                        report.missing.push(relay);
                    }
                }
            }
            report
        });
        while let Some(accepted) = ack_rx.recv().await {
            if accepted {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Drain completed results regularly; the bounded queue counts completed
    /// jobs too so reports cannot accumulate silently on a long-lived server.
    pub fn take_completed(&mut self) -> Result<Vec<DeliveryReport>, Error> {
        let mut reports = Vec::new();
        while let Some(result) = self.jobs.try_join_next() {
            reports.push(result.map_err(|_| Error::Io)?);
        }
        Ok(reports)
    }
    pub async fn flush(&mut self) -> Result<Vec<DeliveryReport>, Error> {
        let mut reports = Vec::new();
        while let Some(result) = self.jobs.join_next().await {
            reports.push(result.map_err(|_| Error::Io)?);
        }
        Ok(reports)
    }
    pub fn health(&self) -> Vec<RelayReport> {
        self.state.lock().expect("pool state").health.report(now())
    }
    pub async fn close(&mut self) {
        self.closed = true;
        self.jobs.abort_all();
        while self.jobs.join_next().await.is_some() {}
        self.state.lock().expect("pool state").recovery.close();
    }
}

async fn read_back(session: &mut RelaySession, event: &Event, limit: Duration) -> bool {
    // The complete REQ/read operation, including authentication, shares one
    // deadline. Session filtering verifies both signature and the exact id.
    timeout(limit, async {
        session
            .subscribe("stored", vec![Filter::new().id(event.id)])
            .await
            .ok()?;
        loop {
            match session.next(limit).await.ok()? {
                Incoming::Event {
                    subscription,
                    event: found,
                } if subscription == "stored" && found.id == event.id => return Some(()),
                Incoming::Eose(id) if id == "stored" => return None,
                // AUTH-required CLOSED can precede the challenge/ACK. The
                // session replays the REQ on AUTH; keep the outer deadline.
                Incoming::Closed(_) => {}
                _ => {}
            }
        }
    })
    .await
    .ok()
    .flatten()
    .is_some()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn jitter() -> f64 {
    rand::random_range(0.75..=1.25)
}

#[cfg(test)]
mod tests;
