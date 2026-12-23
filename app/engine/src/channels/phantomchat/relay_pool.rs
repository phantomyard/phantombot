//! Bounded outbound fan-out. A send returns on the first ACK while the owned
//! task finishes redundancy and relay-specific storage verification. Read-side
//! warm sessions, catch-up and fresh-wrap retries live above this primitive.
//! With a P2P link, each gift wrap also goes straight to its reader's app, and a
//! receipt from there counts like an ACK. Dropping/closing the pool cancels every owned network operation.
use super::relay_health::{RelayHealthTracker, RelayRecovery, RelayReport, PUBLISH_CONFIRM_QUORUM};
use super::relay_session::{Error, Incoming, RelaySession};
use crate::p2p::node::P2pLink;
use crate::turn::harness::AbortSignal;
use futures_util::future::{join_all, select, Either};
use nostr::{Event, EventId, Filter, Keys, RelayUrl};
use std::future::Future;
use std::pin::pin;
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

#[derive(Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    pub relay: String,
    pub event_id: String,
    pub found: bool,
    pub released: bool,
}

// Even a panic/cancelled future must clear the single-flight latch. The guard
// exists before spawn, so aborting an unpolled job also runs this cleanup.
struct ProbeGuard(Arc<Mutex<State>>);
impl Drop for ProbeGuard {
    fn drop(&mut self) {
        let mut state = self.0.lock().expect("pool state");
        let State { health, recovery } = &mut *state;
        recovery.finish_probe(health, false, now());
    }
}

pub struct OutboundRelayPool {
    keys: Keys,
    state: Arc<Mutex<State>>,
    jobs: JoinSet<DeliveryReport>,
    probes: JoinSet<RecoveryReport>,
    timing: ReadbackTiming,
    closed: bool,
    direct: Option<P2pLink>,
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
            probes: JoinSet::new(),
            timing,
            closed: false,
            direct: None,
        })
    }

    /// `setPublishObserver`.
    pub fn set_direct(&mut self, link: P2pLink) {
        self.direct = Some(link);
    }

    /// False when neither a relay nor the reader's app took it. Success means
    /// ACKNOWLEDGED only;
    /// flush reports storage separately, with a two-copy confirmation quorum.
    /// Busy callers must drain rather than grow the background queue forever.
    pub async fn publish(&mut self, event: Event) -> Result<bool, Error> {
        self.publish_guarded(event, AbortSignal::new()).await
    }

    /// Keep the turn's effective signal in the fan-out jobs, including retries
    /// that can run after the first relay has acknowledged the reply.
    pub async fn publish_guarded(
        &mut self,
        event: Event,
        effective: AbortSignal,
    ) -> Result<bool, Error> {
        if effective.is_aborted() {
            return Ok(false);
        }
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
        let (link, wrap) = (self.direct.clone(), event.clone());
        let direct = async move {
            match link {
                Some(link) => link.route(&wrap).await,
                None => false,
            }
        };
        if targets.is_empty() {
            return Ok(direct.await);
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
                let effective = effective.clone();
                async move {
                    if effective.is_aborted() {
                        return None;
                    }
                    let start = Instant::now();
                    let mut session = RelaySession::connect(&relay, keys).await.ok();
                    let accepted = match session.as_mut() {
                        Some(session) => session
                            .publish_when(&event, || !effective.is_aborted())
                            .await
                            .is_ok(),
                        None => false,
                    };
                    if !accepted && effective.is_aborted() {
                        if let Some(session) = session.as_mut() {
                            session.close().await;
                        }
                        return None;
                    }
                    state.lock().expect("pool state").health.record_accept(
                        &relay,
                        start.elapsed().as_secs_f64() * 1000.0,
                        accepted,
                        now(),
                        jitter(),
                    );
                    let _ = tx.send(accepted).await;
                    Some((relay, session, accepted))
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
            let checked = join_all(outcomes.into_iter().flatten().map(
                |(relay, mut session, accepted)| {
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
                },
            ))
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
        let relays = async move {
            while let Some(accepted) = ack_rx.recv().await {
                if accepted {
                    return true;
                }
            }
            false
        };
        // `direct` first: its frame leaves on the first poll, whoever wins.
        Ok(either(direct, relays).await)
    }

    /// Offer from the fixed-rate inbound poll, never from publish. This starts
    /// at most one owned, relay-specific probe per jittered minute. No sleeping
    /// timer/task is installed; an undrained result applies backpressure too.
    pub fn offer_recovery_probe(&mut self, at_ms: u64) -> Result<bool, Error> {
        self.offer_probe(at_ms, jitter())
    }
    fn offer_probe(&mut self, at_ms: u64, factor: f64) -> Result<bool, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if !self.probes.is_empty() {
            return Ok(false);
        }
        let request = {
            let mut state = self.state.lock().expect("pool state");
            let State { health, recovery } = &mut *state;
            recovery.begin_probe(health, at_ms, factor)
        };
        let Some(request) = request else {
            return Ok(false);
        };
        let guard = ProbeGuard(self.state.clone());
        let keys = self.keys.clone();
        let limit = self.timing.timeout;
        self.probes.spawn(async move {
            // Connect, AUTH and the exact-id query share the hard deadline.
            // The nested read timeout can become ready in the same poll as
            // this outer timeout; never start a graceful close once the hard
            // deadline is spent, or a timed-out probe would send a Close frame
            // instead of dropping the socket.
            let deadline = Instant::now() + limit;
            let found = timeout(limit, async {
                let id = EventId::from_hex(&request.event_id).ok()?;
                let mut session = RelaySession::connect(&request.relay, keys).await.ok()?;
                let found = read_back_id(&mut session, id, limit).await;
                if Instant::now() < deadline {
                    session.close().await;
                }
                Some(found)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
            let released = {
                let mut state = guard.0.lock().expect("pool state");
                let State { health, recovery } = &mut *state;
                recovery.finish_probe(health, found, now())
            };
            RecoveryReport {
                relay: request.relay,
                event_id: request.event_id,
                found,
                released,
            }
        });
        Ok(true)
    }
    /// A miss never adds strikes or changes stored-copy statistics. Only the
    /// exact event's verified presence can release a dropping quarantine.
    pub fn take_recovery_completed(&mut self) -> Result<Vec<RecoveryReport>, Error> {
        let mut reports = Vec::new();
        while let Some(result) = self.probes.try_join_next() {
            reports.push(result.map_err(|_| Error::Io)?);
        }
        Ok(reports)
    }

    /// For a sender that lives as long as the daemon: clears finished jobs, and
    /// waits for one when the pool is full of running ones.
    pub async fn make_room(&mut self) {
        while self.jobs.try_join_next().is_some() {}
        while self.jobs.len() >= MAX_INFLIGHT {
            self.jobs.join_next().await;
        }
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
        self.probes.abort_all();
        while self.jobs.join_next().await.is_some() {}
        while self.probes.join_next().await.is_some() {}
        self.state.lock().expect("pool state").recovery.close();
    }
}

/// True as soon as one of them is, false once both are not.
async fn either(a: impl Future<Output = bool>, b: impl Future<Output = bool>) -> bool {
    match select(pin!(a), pin!(b)).await {
        Either::Left((true, _)) | Either::Right((true, _)) => true,
        Either::Left((false, b)) => b.await,
        Either::Right((false, a)) => a.await,
    }
}

async fn read_back(session: &mut RelaySession, event: &Event, limit: Duration) -> bool {
    read_back_id(session, event.id, limit).await
}

async fn read_back_id(session: &mut RelaySession, event_id: EventId, limit: Duration) -> bool {
    // The complete REQ/read operation, including authentication, shares one
    // deadline. Session filtering verifies both signature and the exact id.
    timeout(limit, async {
        session
            .subscribe("stored", vec![Filter::new().id(event_id)])
            .await
            .ok()?;
        loop {
            match session.next(limit).await.ok()? {
                Incoming::Event {
                    subscription,
                    event: found,
                } if subscription == "stored" && found.id == event_id => return Some(()),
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
