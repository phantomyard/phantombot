use super::*;
use nostr::Event;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::time::Instant;
use tokio_tungstenite::tungstenite::{accept, Message};

const WAIT: Duration = Duration::from_secs(10);

/// A relay that takes `ticks_per_connection` events, then hangs up. Every event
/// comes out with the number of the connection it was sent on.
fn relay(ticks_per_connection: usize) -> (String, mpsc::Receiver<(usize, Event)>) {
    relay_that(ticks_per_connection, true)
}

fn relay_that(
    ticks_per_connection: usize,
    answers: bool,
) -> (String, mpsc::Receiver<(usize, Event)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (connection, socket) in listener.incoming().enumerate() {
            let mut peer = accept(socket.unwrap()).unwrap();
            for _ in 0..ticks_per_connection {
                let Ok(Message::Text(text)) = peer.read() else {
                    break;
                };
                let frame: Value = serde_json::from_str(&text).unwrap();
                let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                let ok = json!(["OK", event.id.to_hex(), true, ""]);
                if tx.send((connection, event)).is_err() {
                    return;
                }
                if answers {
                    let _ = peer.send(Message::Text(ok.to_string().into()));
                }
            }
        }
    });
    (url, rx)
}

struct Room {
    dir: tempfile::TempDir,
    keys: Keys,
    human: PublicKey,
}

impl Room {
    fn new() -> Self {
        let room = Self {
            dir: tempfile::tempdir().unwrap(),
            keys: Keys::generate(),
            human: Keys::generate().public_key(),
        };
        room.members(json!({"roster": [room.human.to_hex(), room.keys.public_key().to_hex()]}));
        room
    }

    fn members(&self, state: Value) {
        let path = self
            .dir
            .path()
            .join(crate::channels::group_state::GROUP_STATE_FILE);
        std::fs::write(path, json!({"group:room": state}).to_string()).unwrap();
    }

    fn work(&self, every: Duration, relays: &[&str]) -> Working {
        let dots = Dots {
            dir: self.dir.path().to_owned(),
            group: "room".into(),
            keys: self.keys.clone(),
            every,
        };
        dots.start(relays.iter().map(|url| url.to_string()).collect())
    }
}

#[test]
fn the_dots_tick_for_the_group_and_stop_with_the_run() {
    let room = Room::new();
    let (url, events) = relay(usize::MAX);
    let working = room.work(Duration::from_millis(20), &[&url]);
    for _ in 0..3 {
        let (connection, event) = events.recv_timeout(WAIT).unwrap();
        assert_eq!((connection, event.kind.as_u16()), (0, 20001));
        assert_eq!(event.content, "");
        assert_eq!(event.pubkey, room.keys.public_key());
        // Never ourselves: this phantom's own listener needs no dots.
        let expected = json!([["group", "room"], ["p", room.human.to_hex()]]);
        assert_eq!(json!(event.tags), expected);
    }
    drop(working);
    assert_stop_is_last(&events);
}

/// Everything on the first connection, and nothing behind the stop.
fn assert_stop_is_last(events: &mpsc::Receiver<(usize, Event)>) {
    loop {
        let (connection, event) = events.recv_timeout(WAIT).unwrap();
        assert_eq!(connection, 0);
        if event.content == "stop" {
            break;
        }
    }
    assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn a_relay_that_hangs_up_gets_a_new_connection_before_the_dots_go_out() {
    let room = Room::new();
    let (url, events) = relay(1);
    let every = Duration::from_secs(2);
    let _working = room.work(every, &[&url]);
    assert_eq!(events.recv_timeout(WAIT).unwrap().0, 0);
    let first = Instant::now();
    assert_eq!(events.recv_timeout(WAIT).unwrap().0, 1);
    // At its own tick, not after the longer wait for a relay that is down.
    assert!(first.elapsed() < every * 2, "{:?}", first.elapsed());
}

#[test]
fn someone_who_left_sees_nothing_and_a_removed_phantom_shows_nothing() {
    let room = Room::new();
    let (url, events) = relay(usize::MAX);
    let _working = room.work(Duration::from_millis(20), &[&url]);
    events.recv_timeout(WAIT).unwrap();
    room.members(json!({"roster": [room.human.to_hex()], "left": true}));
    std::thread::sleep(Duration::from_millis(200));
    events.try_iter().for_each(drop);
    assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
}

/// The end of a run with a healthy relay next to `other`. Well under
/// `STOP_WAIT`: the drop was told that the stop is out, it did not give up.
fn end_next_to(other: &str, ready: impl FnOnce()) {
    let room = Room::new();
    let (url, events) = relay(usize::MAX);
    let working = room.work(Duration::from_millis(20), &[other, &url]);
    events.recv_timeout(WAIT).unwrap();
    ready();
    let ending = Instant::now();
    drop(working);
    let took = ending.elapsed();
    assert!(took < STOP_WAIT / 2, "{took:?}");
    assert_stop_is_last(&events);
}

#[test]
fn a_relay_that_never_finishes_connecting_does_not_hold_up_the_report() {
    // Accepts the connection in the kernel and never says a word.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    end_next_to(&format!("ws://{}", listener.local_addr().unwrap()), || {});
}

#[test]
fn a_relay_that_never_answers_a_tick_gets_its_stop_and_does_not_hold_up_the_report() {
    let (mute, heard) = relay_that(usize::MAX, false);
    end_next_to(&mute, || {
        assert_eq!(heard.recv_timeout(WAIT).unwrap().1.content, "");
    });
    // Behind the unanswered tick, on the same connection.
    assert_stop_is_last(&heard);
}

#[test]
fn a_phantom_without_phantomchat_shows_nothing() {
    let dir = tempfile::tempdir().unwrap();
    assert!(show(dir.path(), "phantomchat:group:room").is_none());
}
