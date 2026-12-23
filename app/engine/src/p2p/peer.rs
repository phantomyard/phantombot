//! One WebRTC data channel to one peer (`src/p2p/peerConnection.ts`), on the
//! `webrtc` crate. It moves frames and never reads them.
//!
//! A phantombot from before the Rust engine cannot open a channel with this one:
//! its werift waits for the ICE controlling side to open SCTP, this crate for
//! the DTLS client. Those pairs stay on the relays until both are updated.
//!
//! The crate skips a candidate it cannot reach, so nothing here corresponds to
//! `iceErrorGuard.ts`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::error::Result;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceConnectionState, RTCIceServer, RTCPeerConnectionIceEvent,
    RTCPeerConnectionState, RTCSessionDescription,
};

use super::signaling::Signal;
use crate::log;

/// Both ends must use this label; the app checks it.
const DATA_CHANNEL_LABEL: &str = "phantomchat-bridge";
/// The app keeps the same clock (#61).
const PING_INTERVAL: Duration = Duration::from_secs(30);
const PONG_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerState {
    Connecting,
    /// The channel is open. The transport connects a little earlier, and a
    /// frame sent then would be lost.
    Connected,
    Failed,
    Closed,
}

impl PeerState {
    pub fn name(self) -> &'static str {
        match self {
            PeerState::Connecting => "connecting",
            PeerState::Connected => "connected",
            PeerState::Failed => "failed",
            PeerState::Closed => "closed",
        }
    }
}

/// What a peer tells the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Signal(Signal),
    Frame(String),
    State(PeerState),
}

/// The peer connection the node drives. Dropping it closes the connection.
pub trait Peer: Send {
    /// Makes the offer. Only the initiator calls this.
    fn start(&self);
    fn signal(&self, signal: Signal);
    fn send(&self, frame: String);
}

#[derive(Debug, Clone)]
pub struct PeerSettings {
    /// Empty: this machine's own addresses only.
    pub stun_servers: Vec<String>,
    /// Local addresses to use. A wildcard is every interface but loopback.
    pub bind: Vec<String>,
}

impl PeerSettings {
    pub fn new(stun_servers: Vec<String>) -> Self {
        Self {
            stun_servers,
            bind: vec!["0.0.0.0:0".into(), "[::]:0".into()],
        }
    }
}

enum Command {
    Start,
    Signal(Signal),
    Send(String),
}

struct Handle(UnboundedSender<Command>);

impl Peer for Handle {
    fn start(&self) {
        let _ = self.0.send(Command::Start);
    }
    fn signal(&self, signal: Signal) {
        let _ = self.0.send(Command::Signal(signal));
    }
    fn send(&self, frame: String) {
        let _ = self.0.send(Command::Send(frame));
    }
}

/// Opens a connection on the current tokio runtime. `name` is for the log.
pub fn connect(
    name: String,
    settings: &PeerSettings,
    report: impl Fn(Report) + Send + Sync + 'static,
) -> Box<dyn Peer> {
    let (commands, inbox) = unbounded_channel();
    let settings = settings.clone();
    tokio::spawn(async move {
        report(Report::State(PeerState::Connecting));
        let end = match run(&name, settings, inbox, &report).await {
            Ok(end) => end,
            Err(error) => {
                log::warn(
                    &format!("[p2p] connection to {name} failed"),
                    &[("error", error.to_string().into())],
                );
                PeerState::Failed
            }
        };
        report(Report::State(end));
    });
    Box::new(Handle(commands))
}

/// What the WebRTC stack tells the connection's task.
enum Event {
    Candidate(RTCIceCandidateInit),
    Ended(PeerState),
    Channel(Arc<dyn DataChannel>),
    Open,
    Message(String),
}

struct Events(UnboundedSender<Event>);

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(candidate) = event.candidate.to_json() {
            let _ = self.0.send(Event::Candidate(candidate));
        }
    }

    // Both states are watched: the connection can stay "connected" after its
    // path has died, and only the ICE state says so (#274).
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let end = match state {
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Disconnected => {
                PeerState::Failed
            }
            RTCPeerConnectionState::Closed => PeerState::Closed,
            _ => return,
        };
        let _ = self.0.send(Event::Ended(end));
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        if matches!(
            state,
            RTCIceConnectionState::Failed | RTCIceConnectionState::Disconnected
        ) {
            let _ = self.0.send(Event::Ended(PeerState::Failed));
        }
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let _ = self.0.send(Event::Channel(channel));
    }
}

async fn run(
    name: &str,
    settings: PeerSettings,
    mut commands: UnboundedReceiver<Command>,
    report: &(impl Fn(Report) + Send + Sync),
) -> Result<PeerState> {
    let (events, mut happened) = unbounded_channel();
    let servers = settings.stun_servers.into_iter().map(|url| RTCIceServer {
        urls: vec![url],
        ..Default::default()
    });
    let pc = PeerConnectionBuilder::new()
        .with_configuration(
            RTCConfigurationBuilder::new()
                .with_ice_servers(servers.collect())
                .build(),
        )
        .with_handler(Arc::new(Events(events.clone())))
        .with_udp_addrs(settings.bind)
        .build()
        .await?;
    let mut link = Link {
        name,
        pc: &pc,
        events,
        report,
        channel: None,
        described: false,
        early: Vec::new(),
        heard: Instant::now(),
    };
    // Runs from the moment the channel opens.
    let mut ping: Option<Interval> = None;
    let end = loop {
        let step = tokio::select! {
            command = commands.recv() => match command {
                Some(command) => link.command(command).await,
                None => break Ok(PeerState::Closed),
            },
            Some(event) = happened.recv() => match event {
                Event::Ended(state) => break Ok(state),
                Event::Open => {
                    link.heard = Instant::now();
                    let mut ticks = interval_at(link.heard + PING_INTERVAL, PING_INTERVAL);
                    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
                    ping = Some(ticks);
                    (link.report)(Report::State(PeerState::Connected));
                    Ok(())
                }
                event => link.event(event).await,
            },
            _ = async { ping.as_mut().expect("open").tick().await }, if ping.is_some() => {
                if link.heard.elapsed() > PONG_TIMEOUT {
                    log::info(&format!("[p2p] peer {name} pong timeout"), &[]);
                    break Ok(PeerState::Failed);
                }
                link.send("PING").await;
                Ok(())
            }
        };
        if let Err(error) = step {
            break Err(error);
        }
    };
    let _ = pc.close().await;
    end
}

struct Link<'a, C, R> {
    name: &'a str,
    pc: &'a C,
    events: UnboundedSender<Event>,
    report: &'a R,
    channel: Option<Arc<dyn DataChannel>>,
    /// The remote description is set. Candidates that beat it wait in `early`.
    described: bool,
    early: Vec<RTCIceCandidateInit>,
    /// When the peer last sent anything.
    heard: Instant,
}

impl<C: PeerConnection, R: Fn(Report)> Link<'_, C, R> {
    async fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Start => {
                let channel = self
                    .pc
                    .create_data_channel(DATA_CHANNEL_LABEL, None)
                    .await?;
                self.bind(channel);
                let offer = self.pc.create_offer(None).await?;
                let sdp = self.describe(offer).await?;
                (self.report)(Report::Signal(Signal::Offer { sdp }));
            }
            Command::Signal(Signal::Offer { sdp }) => {
                self.remote(RTCSessionDescription::offer(sdp)?).await?;
                let answer = self.pc.create_answer(None).await?;
                let sdp = self.describe(answer).await?;
                (self.report)(Report::Signal(Signal::Answer { sdp }));
            }
            Command::Signal(Signal::Answer { sdp }) => {
                self.remote(RTCSessionDescription::answer(sdp)?).await?;
            }
            Command::Signal(Signal::Candidate {
                candidate,
                sdp_mid,
                sdp_m_line_index,
            }) => {
                let candidate = RTCIceCandidateInit {
                    candidate,
                    sdp_mid,
                    sdp_mline_index: sdp_m_line_index,
                    ..Default::default()
                };
                if self.described {
                    self.pc.add_ice_candidate(candidate).await?;
                } else {
                    self.early.push(candidate);
                }
            }
            // The node handles both.
            Command::Signal(Signal::Bye | Signal::Hello) => {}
            Command::Send(frame) => self.send(&frame).await,
        }
        Ok(())
    }

    /// Sets the local description, and returns it as the peer should see it.
    async fn describe(&self, description: RTCSessionDescription) -> Result<String> {
        let fallback = description.sdp.clone();
        self.pc.set_local_description(description).await?;
        let local = self.pc.local_description().await;
        Ok(local.map_or(fallback, |local| local.sdp))
    }

    async fn remote(&mut self, description: RTCSessionDescription) -> Result<()> {
        self.pc.set_remote_description(description).await?;
        self.described = true;
        for candidate in std::mem::take(&mut self.early) {
            self.pc.add_ice_candidate(candidate).await?;
        }
        Ok(())
    }

    fn bind(&mut self, channel: Arc<dyn DataChannel>) {
        self.channel = Some(channel.clone());
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(event) = channel.poll().await {
                let event = match event {
                    DataChannelEvent::OnOpen => Event::Open,
                    DataChannelEvent::OnMessage(message) => {
                        Event::Message(String::from_utf8_lossy(&message.data).into_owned())
                    }
                    // Our own close ends the task first, so this is the peer's.
                    DataChannelEvent::OnClose => Event::Ended(PeerState::Failed),
                    _ => continue,
                };
                if events.send(event).is_err() {
                    break;
                }
            }
        });
    }

    async fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Candidate(candidate) if !candidate.candidate.is_empty() => {
                (self.report)(Report::Signal(Signal::Candidate {
                    candidate: candidate.candidate,
                    sdp_mid: candidate.sdp_mid,
                    sdp_m_line_index: candidate.sdp_mline_index,
                }));
            }
            Event::Channel(channel) => self.bind(channel),
            Event::Message(text) => {
                self.heard = Instant::now();
                match text.as_str() {
                    "PING" => self.send("PONG").await,
                    "PONG" => {}
                    _ => (self.report)(Report::Frame(text)),
                }
            }
            Event::Candidate(_) | Event::Ended(_) | Event::Open => {}
        }
        Ok(())
    }

    /// A lost frame still arrives through a relay, so a failure is only logged.
    async fn send(&self, frame: &str) {
        let Some(channel) = &self.channel else { return };
        if let Err(error) = channel.send_text(frame).await {
            log::debug(
                &format!("[p2p] send to {} failed", self.name),
                &[("error", error.to_string().into())],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn next(reports: &mut UnboundedReceiver<Report>) -> Report {
        let wait = Duration::from_secs(30);
        tokio::time::timeout(wait, reports.recv())
            .await
            .expect("in time")
            .expect("running")
    }

    fn peer(bind: &str) -> (Box<dyn Peer>, UnboundedReceiver<Report>) {
        let (sender, reports) = unbounded_channel();
        let settings = PeerSettings {
            stun_servers: Vec::new(),
            bind: vec![bind.into()],
        };
        let report = move |report| drop(sender.send(report));
        (connect("test".into(), &settings, report), reports)
    }

    /// Hands signals across until `reports` has something else to say.
    async fn until(
        reports: &mut UnboundedReceiver<Report>,
        own: &dyn Peer,
        others: &mut UnboundedReceiver<Report>,
        other: &dyn Peer,
    ) -> Report {
        loop {
            tokio::select! {
                report = next(reports) => match report {
                    Report::Signal(signal) => other.signal(signal),
                    Report::State(PeerState::Connecting) => {}
                    report => return report,
                },
                // Matched in the body: a refutable pattern here would drop a
                // state report and stop listening to `others` for this round.
                Some(report) = others.recv() => {
                    if let Report::Signal(signal) = report {
                        own.signal(signal);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn pings_are_answered_and_never_surface_and_a_close_is_noticed() {
        let (a, mut from_a) = peer("127.0.0.1:0");
        let (b, mut from_b) = peer("127.0.0.1:0");
        a.start();
        let opened = until(&mut from_a, &*a, &mut from_b, &*b).await;
        assert_eq!(opened, Report::State(PeerState::Connected));
        // `b` answers the ping, and `a` keeps the answer to itself.
        a.send("PING".into());
        a.send("one".into());
        let mut heard = until(&mut from_b, &*b, &mut from_a, &*a).await;
        if heard == Report::State(PeerState::Connected) {
            heard = until(&mut from_b, &*b, &mut from_a, &*a).await;
        }
        assert_eq!(heard, Report::Frame("one".into()));
        b.send("two".into());
        let heard = until(&mut from_a, &*a, &mut from_b, &*b).await;
        assert_eq!(heard, Report::Frame("two".into()));

        drop(b);
        let ended = until(&mut from_a, &*a, &mut from_b, &*a).await;
        assert!(matches!(
            ended,
            Report::State(PeerState::Failed | PeerState::Closed)
        ));
    }

    #[tokio::test]
    async fn a_broken_offer_or_an_unusable_address_ends_the_connection() {
        let (offered, mut reports) = peer("127.0.0.1:0");
        offered.signal(Signal::Offer { sdp: "junk".into() });
        let (_unusable, mut unbound) = peer("192.0.2.1:0");
        for reports in [&mut reports, &mut unbound] {
            assert_eq!(next(reports).await, Report::State(PeerState::Connecting));
            assert_eq!(next(reports).await, Report::State(PeerState::Failed));
        }
    }
}
