use super::*;
use nostr::{EventBuilder, Kind, PublicKey, Tag};
use std::sync::{Arc, Mutex};
use tokio::time::timeout;

const LOW: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const HIGH: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

type Calls = Arc<Mutex<Vec<String>>>;

struct FakePeer {
    name: String,
    calls: Calls,
}

impl FakePeer {
    fn call(&self, what: String) {
        let line = format!("{} {what}", self.name);
        self.calls.lock().unwrap().push(line);
    }
}

impl Peer for FakePeer {
    fn start(&self) {
        self.call("start".into());
    }
    fn signal(&self, signal: Signal) {
        self.call(serde_json::to_string(&signal).unwrap());
    }
    fn send(&self, frame: String) {
        self.call(frame);
    }
}

impl Drop for FakePeer {
    fn drop(&mut self) {
        self.call("close".into());
    }
}

type FakeConnect = Box<dyn FnMut(&str, PeerReport) -> Box<dyn Peer>>;
type FakeDeliver = Box<dyn Fn(Event) -> bool>;

struct Rig {
    node: Node<FakeConnect, FakeDeliver>,
    calls: Calls,
    delivered: Arc<Mutex<Vec<String>>>,
    listening: Arc<Mutex<bool>>,
}

/// Peers are named `#1`, `#2`, … in the order the node opened them.
fn rig(own: &str) -> Rig {
    let calls = Calls::default();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let listening = Arc::new(Mutex::new(true));
    let (log, inbox, open) = (calls.clone(), delivered.clone(), listening.clone());
    let mut opened = 0;
    let node = Node::new(
        own.into(),
        Box::new(move |_: &str, _| {
            opened += 1;
            Box::new(FakePeer {
                name: format!("#{opened}"),
                calls: log.clone(),
            }) as Box<dyn Peer>
        }) as Box<dyn FnMut(&str, PeerReport) -> Box<dyn Peer>>,
        Box::new(move |wrap: Event| {
            inbox.lock().unwrap().push(wrap.id.to_hex());
            *open.lock().unwrap()
        }) as Box<dyn Fn(Event) -> bool>,
    );
    Rig {
        node,
        calls,
        delivered,
        listening,
    }
}

impl Rig {
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
    fn send(&mut self, recipient: &str, id: &str) -> oneshot::Receiver<bool> {
        let (acked, receipt) = oneshot::channel();
        self.node.outbound(Outbound {
            frame: format!("frame-{id}"),
            recipient: recipient.into(),
            id: id.into(),
            acked,
        });
        receipt
    }
    fn state(&mut self, peer: &str, session: u64, state: PeerState) {
        self.node.report(peer, session, Report::State(state));
    }
    fn hear(&mut self, peer: &str, session: u64, frame: &str) {
        self.node.report(peer, session, Report::Frame(frame.into()));
    }
}

fn offer(sdp: &str) -> Signal {
    Signal::Offer { sdp: sdp.into() }
}

fn wrap_to(recipient: &str) -> Event {
    EventBuilder::new(Kind::from(1059), "sealed")
        .tag(Tag::public_key(PublicKey::from_hex(recipient).unwrap()))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

fn event_frame(wrap: &Event) -> String {
    format!("[\"EVENT\",{}]", wrap.as_json())
}

#[test]
fn the_smaller_key_offers_and_queued_frames_wait_for_the_channel() {
    let mut rig = rig(LOW);
    let _receipts = [rig.send(HIGH, "a"), rig.send(HIGH, "b")];
    assert_eq!(rig.calls(), ["#1 start"]);
    rig.state(HIGH, 1, PeerState::Connecting);
    assert!(rig.calls().is_empty());
    rig.state(HIGH, 1, PeerState::Connected);
    assert_eq!(rig.calls(), ["#1 frame-a", "#1 frame-b"]);
    let _receipt = rig.send(HIGH, "c");
    assert_eq!(rig.calls(), ["#1 frame-c"]);
    assert!(rig.node.signals.is_empty());
}

#[test]
fn the_larger_key_asks_for_an_offer_once() {
    let mut rig = rig(HIGH);
    let _receipts = [rig.send(LOW, "a"), rig.send(LOW, "b")];
    assert!(rig.calls().is_empty());
    assert_eq!(rig.node.signals, [(LOW.to_string(), Signal::Hello)]);
    // The nudge the other way round: both sides never offer.
    rig.node.signal(LOW, Signal::Hello);
    assert!(rig.calls().is_empty());
}

#[test]
fn a_nudge_makes_the_initiator_offer() {
    let mut rig = rig(LOW);
    rig.node.signal(HIGH, Signal::Hello);
    assert_eq!(rig.calls(), ["#1 start"]);
}

#[test]
fn only_a_new_offer_after_an_offer_starts_a_new_connection() {
    let mut rig = rig(HIGH);
    let early = Signal::Candidate {
        candidate: "early".into(),
        sdp_mid: None,
        sdp_m_line_index: None,
    };
    rig.node.signal(LOW, early);
    assert!(rig.calls()[0].starts_with("#1 "));
    rig.node.signal(LOW, offer("one"));
    assert_eq!(rig.calls(), [r##"#1 {"t":"offer","sdp":"one"}"##]);
    // The peer already talks to us, so there is nothing to ask for.
    let _receipt = rig.send(LOW, "a");
    assert!(rig.node.signals.is_empty());
    rig.node.signal(LOW, offer("one"));
    assert!(rig.calls().is_empty(), "a relay delivered it twice");
    rig.node.signal(LOW, offer("two"));
    assert_eq!(
        rig.calls(),
        ["#1 close", r##"#2 {"t":"offer","sdp":"two"}"##]
    );
    // Late news of the old connection does not touch the new one.
    rig.state(LOW, 1, PeerState::Closed);
    assert!(rig.calls().is_empty());
}

#[test]
fn a_lost_peer_is_dialled_again_by_the_next_frame() {
    for end in [PeerState::Failed, PeerState::Closed] {
        let mut rig = rig(LOW);
        let _first = rig.send(HIGH, "a");
        rig.state(HIGH, 1, end);
        assert_eq!(rig.calls(), ["#1 start", "#1 close"]);
        let _second = rig.send(HIGH, "b");
        rig.state(HIGH, 2, PeerState::Connected);
        assert_eq!(rig.calls(), ["#2 start", "#2 frame-b"]);
    }
    let mut rig = rig(LOW);
    let _receipt = rig.send(HIGH, "a");
    rig.node.signal(HIGH, Signal::Bye);
    assert_eq!(rig.calls(), ["#1 start", "#1 close"]);
}

#[test]
fn the_queue_keeps_the_newest_frames() {
    let mut rig = rig(LOW);
    let _receipts: Vec<_> = (0..70).map(|i| rig.send(HIGH, &i.to_string())).collect();
    rig.calls();
    rig.state(HIGH, 1, PeerState::Connected);
    let sent = rig.calls();
    assert_eq!((sent.len(), &*sent[0]), (64, "#1 frame-6"));
}

#[test]
fn a_copy_to_ourselves_opens_no_connection() {
    let mut rig = rig(LOW);
    let mut receipt = rig.send(LOW, "a");
    assert!(rig.calls().is_empty());
    assert_eq!(
        receipt.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
}

#[test]
fn only_the_reader_can_confirm_a_wrap() {
    let mut rig = rig(LOW);
    let third = "2".repeat(64);
    let (mut a, mut again) = (rig.send(HIGH, "a"), rig.send(HIGH, "a"));
    let _other = rig.send(&third, "z");
    rig.hear(&third, 2, r#"["OK","a",true,"p2p"]"#);
    rig.hear(HIGH, 1, r#"["OK","b",true,"p2p"]"#);
    assert!(a.try_recv().is_err());
    rig.hear(HIGH, 1, r#"["OK","a",true,"p2p"]"#);
    assert_eq!((a.try_recv(), again.try_recv()), (Ok(true), Ok(true)));
    // A refusal is an answer too, and comes at once.
    let mut refused = rig.send(HIGH, "c");
    rig.hear(HIGH, 1, r#"["OK","c",false,"no"]"#);
    assert_eq!(refused.try_recv(), Ok(false));
    assert!(rig.delivered.lock().unwrap().is_empty());
}

#[test]
fn a_lost_peer_ends_the_wait_and_old_waits_are_forgotten() {
    let mut rig = rig(LOW);
    let mut a = rig.send(HIGH, "a");
    rig.state(HIGH, 1, PeerState::Failed);
    assert_eq!(a.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    drop(rig.send(HIGH, "timed out"));
    let _b = rig.send(HIGH, "b");
    assert_eq!(rig.node.waiting.len(), 1);
}

#[test]
fn a_wrap_that_arrives_is_delivered_then_confirmed() {
    let mut rig = rig(HIGH);
    rig.node.signal(LOW, offer("one"));
    rig.state(LOW, 1, PeerState::Connected);
    rig.calls();
    let wrap = wrap_to(HIGH);
    rig.hear(LOW, 1, &event_frame(&wrap));
    assert_eq!(*rig.delivered.lock().unwrap(), [wrap.id.to_hex()]);
    let receipt = format!("#1 [\"OK\",\"{}\",true,\"p2p\"]", wrap.id);
    assert_eq!(rig.calls(), [receipt]);

    // Not ours to confirm.
    rig.hear(LOW, 1, &event_frame(&wrap_to(LOW)));
    // Nobody read it.
    *rig.listening.lock().unwrap() = false;
    rig.hear(LOW, 1, &event_frame(&wrap));
    rig.hear(LOW, 1, "not a frame");
    rig.hear(LOW, 1, r#"["EVENT",{"kind":1059}]"#);
    assert!(rig.calls().is_empty());
    assert_eq!(rig.delivered.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn the_link_carries_gift_wraps_and_reports_the_receipt() {
    let (outbound, mut frames) = unbounded_channel();
    let link = P2pLink(outbound);
    let note = EventBuilder::text_note("hi")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    assert!(!link.route(&note).await);
    assert!(frames.try_recv().is_err());

    let wrap = wrap_to(HIGH);
    for (answer, confirmed) in [(Some(true), true), (Some(false), false), (None, false)] {
        let (routed, _) = tokio::join!(link.route(&wrap), async {
            let sent = frames.recv().await.unwrap();
            assert_eq!((&*sent.recipient, sent.id), (HIGH, wrap.id.to_hex()));
            assert_eq!(sent.frame, event_frame(&wrap));
            if let Some(answer) = answer {
                sent.acked.send(answer).unwrap();
            }
        });
        assert_eq!(routed, confirmed);
    }
    drop(frames);
    assert!(!link.route(&wrap).await, "the node has stopped");
}

#[tokio::test(start_paused = true)]
async fn a_missing_receipt_costs_two_seconds() {
    let (outbound, _frames) = unbounded_channel();
    let began = tokio::time::Instant::now();
    assert!(!P2pLink(outbound).route(&wrap_to(HIGH)).await);
    assert_eq!(began.elapsed(), ACK_TIMEOUT);
}

/// Two nodes, real WebRTC over the loopback interface, and no relay: signals go
/// from one node straight to the other.
#[tokio::test]
async fn two_nodes_exchange_wraps_over_webrtc() {
    let (a, b) = (Keys::generate(), Keys::generate());
    let hex = |keys: &Keys| keys.public_key().to_hex();
    let mut links = Vec::new();
    let mut inboxes = Vec::new();
    let wires = [(); 2].map(|()| unbounded_channel::<(String, Signal)>());
    let to = [wires[1].0.clone(), wires[0].0.clone()];
    for ((own, (_, mut signals)), to) in [hex(&a), hex(&b)].into_iter().zip(wires).zip(to) {
        let (delivered, inbox) = unbounded_channel();
        let (outbound, mut frames) = unbounded_channel();
        links.push(P2pLink(outbound));
        inboxes.push(inbox);
        let settings = PeerSettings {
            stun_servers: Vec::new(),
            bind: vec!["127.0.0.1:0".into()],
        };
        let mut node = Node::new(
            own.clone(),
            move |peer: &str, report| super::super::peer::connect(peer.into(), &settings, report),
            move |wrap| delivered.send(wrap).is_ok(),
        );
        tokio::spawn(async move {
            let mut reports = node.reports.take().unwrap();
            loop {
                tokio::select! {
                    Some((sender, signal)) = signals.recv() => node.signal(&sender, signal),
                    Some(sent) = frames.recv() => node.outbound(sent),
                    Some((peer, session, report)) = reports.recv() => {
                        node.report(&peer, session, report);
                    }
                }
                for (_, signal) in node.signals.drain(..) {
                    let _ = to.send((own.clone(), signal));
                }
            }
        });
    }
    // Whoever sends first, and also when the frame needs many packets.
    let long = "x".repeat(60_000);
    for (from, reader, content) in [(1, &a, "hi"), (0, &b, "yo"), (0, &b, &long)] {
        let wrap = EventBuilder::new(Kind::from(1059), content)
            .tag(Tag::public_key(reader.public_key()))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        // The first one may outlast the receipt's two seconds on a busy machine.
        let routed = links[from].route(&wrap).await;
        let got = timeout(Duration::from_secs(30), inboxes[1 - from].recv()).await;
        assert_eq!(got.unwrap().unwrap(), wrap);
        assert!(routed || content == "hi");
    }
}
