//! The P2P node (`src/p2p/node.ts`, `src/p2p/channelBridge.ts`,
//! `src/p2p/index.ts`): sends each gift wrap straight to its reader's app next
//! to the relay copy, and hands the channel the wraps that arrive that way.
//!
//! The relay is always the floor. A wrap that finds no peer, or gets no receipt,
//! costs nothing but the attempt, and one that arrives twice is dropped by the
//! channel's own deduplication. Wraps stay sealed here.
//!
//! Of any two peers, the one with the smaller key makes every offer, so offers
//! never cross. The other sends `hello` to ask for one.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use nostr::{Event, JsonUtil, Keys};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::peer::{Peer, PeerSettings, PeerState, Report};
use super::signaling::{capability_event, Signal, Signaling};
use crate::channels::phantomchat::relay_reader::ReaderTiming;
use crate::log;
use crate::p2p_frame::{build_ok_frame, parse_event_frame, parse_ok_frame};

/// `DEFAULT_MAX_OUTBOX`: frames kept per peer while its channel opens.
const MAX_OUTBOX: usize = 64;
/// How long a receipt can still win against the relays. A live channel answers
/// in well under 100 ms.
pub const ACK_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The way from the channel to its node.
#[derive(Clone)]
pub struct P2pLink(UnboundedSender<Outbound>);

struct Outbound {
    frame: String,
    recipient: String,
    id: String,
    acked: oneshot::Sender<bool>,
}

impl P2pLink {
    /// A link whose peer always gives the same answer, and the wraps it was sent.
    #[cfg(test)]
    pub(crate) fn answering(
        accepted: bool,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (outbound, mut frames) = unbounded_channel::<Outbound>();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = sent.clone();
        tokio::spawn(async move {
            while let Some(outbound) = frames.recv().await {
                log.lock().unwrap().push(outbound.id);
                let _ = outbound.acked.send(accepted);
            }
        });
        (Self(outbound), sent)
    }

    /// `routeOutbound`: true once the reader's app has confirmed it took `wrap`.
    /// False for anything but a gift wrap to someone else, and after
    /// [`ACK_TIMEOUT`].
    pub async fn route(&self, wrap: &Event) -> bool {
        let frame = format!("[\"EVENT\",{}]", wrap.as_json());
        let Some(parsed) = parse_event_frame(&frame) else {
            return false;
        };
        let (acked, receipt) = oneshot::channel();
        let sent = self.0.send(Outbound {
            frame,
            recipient: parsed.recipient_hex,
            id: wrap.id.to_hex(),
            acked,
        });
        sent.is_ok()
            && matches!(
                tokio::time::timeout(ACK_TIMEOUT, receipt).await,
                Ok(Ok(true))
            )
    }
}

/// Starts `persona`'s node on the current tokio runtime. The node runs while the
/// returned future is polled, and dropping that closes every connection.
///
/// `deliver` takes a wrap that arrived, and says whether a listener is there to
/// read it. Errors only on unusable relay addresses.
pub fn start(
    persona: &str,
    keys: Keys,
    relays: &[String],
    stun_servers: Vec<String>,
    deliver: impl Fn(Event) -> bool + 'static,
) -> Result<(P2pLink, impl std::future::Future<Output = ()>), String> {
    let signaling = Signaling::start(keys.clone(), relays, ReaderTiming::default())
        .map_err(|error| format!("{error:?}"))?;
    if let Some(advert) = capability_event(&keys) {
        signaling.publish(advert);
    }
    let settings = PeerSettings::new(stun_servers);
    let (outbound, frames) = unbounded_channel();
    let node = Node::new(
        keys.public_key().to_hex(),
        move |peer: &str, report| super::peer::connect(short(peer).into(), &settings, report),
        deliver,
    );
    log::info(&format!("[p2p] node started for {persona}"), &[]);
    Ok((P2pLink(outbound), run(node, signaling, frames)))
}

async fn run<C, D>(
    mut node: Node<C, D>,
    mut signaling: Signaling,
    mut frames: UnboundedReceiver<Outbound>,
) where
    C: FnMut(&str, PeerReport) -> Box<dyn Peer>,
    D: Fn(Event) -> bool,
{
    let mut reports = node.reports.take().expect("a node runs once");
    loop {
        tokio::select! {
            (sender, signal) = signaling.next() => node.signal(&sender, signal),
            Some(outbound) = frames.recv() => node.outbound(outbound),
            Some((peer, session, report)) = reports.recv() => node.report(&peer, session, report),
        }
        for (peer, signal) in node.signals.drain(..) {
            signaling.send(&peer, &signal);
        }
    }
}

fn short(hex: &str) -> &str {
    hex.get(..8).unwrap_or(hex)
}

type PeerReport = Box<dyn Fn(Report) + Send + Sync>;

struct Connection {
    peer: Box<dyn Peer>,
    /// Tells a report from this connection from one of its predecessors'.
    session: u64,
    open: bool,
    /// An offer or a nudge went out, or the peer sent something.
    negotiating: bool,
    outbox: VecDeque<String>,
}

/// The routing, without any socket: `connect` opens a connection, `signals`
/// collects what to send over Nostr.
struct Node<C, D> {
    own: String,
    connect: C,
    deliver: D,
    connections: HashMap<String, Connection>,
    /// The last offer taken per peer. Another one means the peer restarted and
    /// the connection belongs to a dead session; the same one is a relay
    /// delivering twice.
    offers: HashMap<String, String>,
    /// Keyed by the peer as well, so only the reader can confirm a wrap.
    waiting: HashMap<(String, String), Vec<oneshot::Sender<bool>>>,
    signals: Vec<(String, Signal)>,
    sessions: u64,
    reporter: UnboundedSender<(String, u64, Report)>,
    reports: Option<UnboundedReceiver<(String, u64, Report)>>,
}

impl<C, D> Node<C, D>
where
    C: FnMut(&str, PeerReport) -> Box<dyn Peer>,
    D: Fn(Event) -> bool,
{
    fn new(own: String, connect: C, deliver: D) -> Self {
        let (reporter, reports) = unbounded_channel();
        Self {
            own,
            connect,
            deliver,
            connections: HashMap::new(),
            offers: HashMap::new(),
            waiting: HashMap::new(),
            signals: Vec::new(),
            sessions: 0,
            reporter,
            reports: Some(reports),
        }
    }

    fn initiator(&self, peer: &str) -> bool {
        *self.own < *peer
    }

    fn connection(&mut self, peer: &str) -> &mut Connection {
        if !self.connections.contains_key(peer) {
            self.sessions += 1;
            let (session, reporter, name) = (self.sessions, self.reporter.clone(), peer.to_owned());
            let report = move |report| {
                let _ = reporter.send((name.clone(), session, report));
            };
            let connection = Connection {
                peer: (self.connect)(peer, Box::new(report)),
                session,
                open: false,
                negotiating: false,
                outbox: VecDeque::new(),
            };
            self.connections.insert(peer.to_owned(), connection);
        }
        self.connections.get_mut(peer).expect("inserted")
    }

    /// `onOutbound`.
    fn outbound(&mut self, outbound: Outbound) {
        let peer = outbound.recipient;
        // A copy for our own other devices: only relays reach those.
        if peer == self.own {
            return;
        }
        self.waiting.retain(|_, waiting| {
            waiting.retain(|acked| !acked.is_closed());
            !waiting.is_empty()
        });
        let key = (peer.clone(), outbound.id);
        self.waiting.entry(key).or_default().push(outbound.acked);
        let connection = self.connection(&peer);
        if connection.open {
            connection.peer.send(outbound.frame);
            return;
        }
        connection.outbox.push_back(outbound.frame);
        if connection.outbox.len() > MAX_OUTBOX {
            connection.outbox.pop_front();
        }
        self.negotiate(&peer);
    }

    /// `kickstart`: once per connection.
    fn negotiate(&mut self, peer: &str) {
        let initiator = self.initiator(peer);
        let connection = self.connection(peer);
        if std::mem::replace(&mut connection.negotiating, true) {
            return;
        }
        if initiator {
            connection.peer.start();
        } else {
            self.signals.push((peer.to_owned(), Signal::Hello));
        }
    }

    /// `onSignal`.
    fn signal(&mut self, peer: &str, signal: Signal) {
        match &signal {
            Signal::Hello => {
                if self.initiator(peer) {
                    self.negotiate(peer);
                }
                return;
            }
            Signal::Bye => return self.drop_connection(peer),
            Signal::Offer { sdp } => {
                match self.offers.insert(peer.to_owned(), sdp.clone()) {
                    Some(last) if last == *sdp => return,
                    // The first offer keeps the connection: candidates that
                    // overtook it are already in there.
                    None => {}
                    Some(_) => self.drop_connection(peer),
                }
            }
            Signal::Answer { .. } | Signal::Candidate { .. } => {}
        }
        let connection = self.connection(peer);
        connection.negotiating = true;
        connection.peer.signal(signal);
    }

    fn report(&mut self, peer: &str, session: u64, report: Report) {
        let current = self.connections.get_mut(peer);
        let Some(connection) = current.filter(|c| c.session == session) else {
            return;
        };
        match report {
            Report::Signal(signal) => self.signals.push((peer.to_owned(), signal)),
            Report::Frame(frame) => self.frame(peer, &frame),
            Report::State(state) => {
                log::info(
                    &format!("[p2p] peer {} → {}", short(peer), state.name()),
                    &[],
                );
                match state {
                    PeerState::Connecting => {}
                    PeerState::Connected => {
                        connection.open = true;
                        for frame in connection.outbox.drain(..) {
                            connection.peer.send(frame);
                        }
                    }
                    PeerState::Failed | PeerState::Closed => self.drop_connection(peer),
                }
            }
        }
    }

    /// `onPeerFrame`.
    fn frame(&mut self, peer: &str, frame: &str) {
        if let Some(receipt) = parse_ok_frame(frame) {
            let key = (peer.to_owned(), receipt.event_id);
            for acked in self.waiting.remove(&key).unwrap_or_default() {
                let _ = acked.send(receipt.accepted);
            }
            return;
        }
        let Some(parsed) = parse_event_frame(frame) else {
            return;
        };
        let Ok(wrap) = Event::from_json(parsed.wrap.to_string()) else {
            return;
        };
        let id = wrap.id.to_hex();
        // A receipt says the channel has it, so there is none without a listener.
        if (self.deliver)(wrap) && parsed.recipient_hex == self.own {
            if let Some(connection) = self.connections.get(peer) {
                connection.peer.send(build_ok_frame(&id));
            }
        }
    }

    /// Dropping the senders tells everyone waiting on this peer that no receipt
    /// will come.
    fn drop_connection(&mut self, peer: &str) {
        self.connections.remove(peer);
        self.waiting.retain(|(of, _), _| of != peer);
    }
}

#[cfg(test)]
mod tests;
