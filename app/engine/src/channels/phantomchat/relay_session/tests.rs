use super::*;
use nostr::{EventBuilder, Kind};
use serde_json::json;
use std::{
    net::{TcpListener, TcpStream},
    thread,
};
use tokio_tungstenite::tungstenite::{accept, WebSocket};

type Peer = WebSocket<TcpStream>;
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn keys() -> Keys {
    Keys::parse("0000000000000000000000000000000000000000000000000000000000000001").unwrap()
}
fn event() -> Event {
    EventBuilder::text_note("synthetic relay test")
        .sign_with_keys(&keys())
        .unwrap()
}
fn read(peer: &mut Peer) -> Value {
    loop {
        if let Message::Text(text) = peer.read().unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}
fn send(peer: &mut Peer, value: Value) {
    peer.send(Message::Text(value.to_string().into())).unwrap();
}
fn relay(f: impl FnOnce(Peer) + Send + 'static) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        f(accept(socket).unwrap());
    });
    (url, worker)
}

#[test]
fn authenticates_and_replays_subscription_then_retries_rejected_publish() {
    let expected = event();
    let emitted = expected.clone();
    let (url, worker) = relay(move |mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        let publication = read(&mut peer);
        assert_eq!(publication[0], "EVENT");
        send(
            &mut peer,
            json!(["OK", emitted.id.to_hex(), false, "auth-required: login"]),
        );
        send(&mut peer, json!(["AUTH", "test-challenge"]));
        let auth = read(&mut peer);
        assert_eq!(auth[0], "AUTH");
        let auth_event: Event = serde_json::from_value(auth[1].clone()).unwrap();
        auth_event.verify().unwrap();
        assert_eq!(auth_event.kind, Kind::Authentication);
        assert_eq!(auth_event.pubkey, keys().public_key());
        assert!(auth_event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["challenge", "test-challenge"]));
        let relay_url = format!("ws://{}", peer.get_ref().local_addr().unwrap());
        assert!(auth_event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["relay", relay_url.as_str()]));
        send(&mut peer, json!(["OK", auth_event.id.to_hex(), true, ""]));
        assert_eq!(read(&mut peer)[0], "REQ");
        assert_eq!(read(&mut peer), publication);
        // Real inbound delivery while a publish is waiting must be preserved.
        send(&mut peer, json!(["EVENT", "inbox", emitted]));
        send(&mut peer, json!(["EOSE", "inbox"]));
        send(&mut peer, json!(["OK", emitted.id.to_hex(), true, ""]));
        assert_eq!(read(&mut peer), json!(["CLOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe("inbox", vec![Filter::new().kind(Kind::TextNote)])
            .await
            .unwrap();
        session.publish(&expected).await.unwrap();
        assert_eq!(
            session.next(Duration::from_secs(1)).await.unwrap(),
            Incoming::Event {
                subscription: "inbox".into(),
                event: Box::new(expected)
            }
        );
        session.unsubscribe("inbox").await.unwrap();
        assert!(session.buffered.is_empty());
        session.close().await;
        assert_eq!(session.reconnect().await, Err(Error::Closed));
    });
    worker.join().unwrap();
}

#[test]
fn validates_signatures_and_filters_and_ignores_unknown_subscriptions() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        send(&mut peer, json!(["EVENT", "unknown", event()]));
        let wrong_kind = EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(&keys())
            .unwrap();
        send(&mut peer, json!(["EVENT", "inbox", wrong_kind]));
        let mut tampered = serde_json::to_value(event()).unwrap();
        tampered["content"] = json!("changed");
        send(&mut peer, json!(["EVENT", "inbox", tampered]));
        send(&mut peer, json!(["EOSE", "unknown"]));
        send(&mut peer, json!(["EOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe("inbox", vec![Filter::new().kind(Kind::TextNote)])
            .await
            .unwrap();
        assert_eq!(
            session.next(Duration::from_secs(1)).await,
            Ok(Incoming::Eose("inbox".into()))
        );
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn rejected_and_unanswered_auth_are_bounded_errors() {
    for rejected in [true, false] {
        let (url, worker) = relay(move |mut peer| {
            send(&mut peer, json!(["AUTH", "challenge"]));
            let auth = read(&mut peer);
            if rejected {
                send(
                    &mut peer,
                    json!(["OK", auth[1]["id"], false, "rate-limited:"]),
                );
            }
            thread::sleep(Duration::from_millis(100));
        });
        runtime().block_on(async {
            let mut session = RelaySession::connect(&url, keys()).await.unwrap();
            let result = session.next(Duration::from_millis(50)).await;
            assert_eq!(
                result,
                Err(if rejected {
                    Error::AuthRejected
                } else {
                    Error::Timeout
                })
            );
            session.close().await;
        });
        worker.join().unwrap();
    }
}

#[test]
fn reconnect_replays_only_active_subscriptions_and_close_is_terminal() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut first = accept(socket).unwrap();
        assert_eq!(read(&mut first), json!(["REQ", "active", {"kinds":[1]}]));
        assert_eq!(read(&mut first)[0], "REQ");
        assert_eq!(read(&mut first), json!(["CLOSE", "removed"]));
        first.close(None).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut second = accept(socket).unwrap();
        assert_eq!(read(&mut second), json!(["REQ", "active", {"kinds":[1]}]));
        send(&mut second, json!(["EOSE", "active"]));
        let _ = second.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe("active", vec![Filter::new().kind(Kind::TextNote)])
            .await
            .unwrap();
        session
            .subscribe("removed", vec![Filter::new()])
            .await
            .unwrap();
        session.unsubscribe("removed").await.unwrap();
        session.reconnect().await.unwrap();
        assert_eq!(
            session.next(Duration::from_secs(1)).await,
            Ok(Incoming::Eose("active".into()))
        );
        session.close().await;
        assert_eq!(
            session.subscribe("no", vec![Filter::new()]).await,
            Err(Error::Closed)
        );
    });
    worker.join().unwrap();
}

#[test]
fn publish_rejection_does_not_retry_without_auth_required() {
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(
            &mut peer,
            json!(["OK", publication[1]["id"], false, "blocked:"]),
        );
        assert!(matches!(peer.read().unwrap(), Message::Close(_)));
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        assert_eq!(session.publish(&event()).await, Err(Error::PublishRejected));
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn inbound_ping_is_answered_without_an_outbound_publish() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        peer.send(Message::Ping(vec![1, 2, 3].into())).unwrap();
        assert_eq!(peer.read().unwrap(), Message::Pong(vec![1, 2, 3].into()));
        send(&mut peer, json!(["EOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe(
                "inbox",
                vec![Filter::new().custom_tag(
                    nostr::SingleLetterTag::lowercase(nostr::Alphabet::P),
                    keys().public_key().to_hex(),
                )],
            )
            .await
            .unwrap();
        assert_eq!(
            session.next(Duration::from_secs(1)).await,
            Ok(Incoming::Eose("inbox".into()))
        );
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn auth_ok_before_late_closed_retries_only_once() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        send(&mut peer, json!(["AUTH", "challenge"]));
        let auth = read(&mut peer);
        send(&mut peer, json!(["OK", auth[1]["id"], true, ""]));
        assert_eq!(read(&mut peer)[0], "REQ");
        send(
            &mut peer,
            json!(["CLOSED", "inbox", "auth-required: late pre-auth rejection"]),
        );
        assert_eq!(read(&mut peer)[0], "REQ");
        send(
            &mut peer,
            json!(["CLOSED", "inbox", "auth-required: persistent rejection"]),
        );
        assert!(matches!(peer.read().unwrap(), Message::Close(_)));
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe("inbox", vec![Filter::new()])
            .await
            .unwrap();
        assert_eq!(
            session.next(Duration::from_secs(1)).await,
            Ok(Incoming::Closed("inbox".into()))
        );
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn auth_ok_before_publish_rejection_still_retries() {
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(&mut peer, json!(["AUTH", "challenge"]));
        let auth = read(&mut peer);
        send(&mut peer, json!(["OK", auth[1]["id"], true, ""]));
        send(
            &mut peer,
            json!([
                "OK",
                publication[1]["id"],
                false,
                "auth-required: late rejection"
            ]),
        );
        assert_eq!(read(&mut peer), publication);
        send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session.publish(&event()).await.unwrap();
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn unanswered_publish_expires_without_a_relay_reply() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "EVENT");
        // A terminal close proves no retry was silently detached.
        assert!(matches!(peer.read().unwrap(), Message::Close(_)));
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        let started = Instant::now();
        assert_eq!(session.publish(&event()).await, Err(Error::Timeout));
        assert!(started.elapsed() < Duration::from_secs(5));
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn publishes_cannot_buffer_unbounded_inbound_traffic() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        assert_eq!(read(&mut peer)[0], "EVENT");
        let incoming = event();
        for _ in 0..=MAX_BUFFERED {
            send(&mut peer, json!(["EVENT", "inbox", incoming]));
        }
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        session
            .subscribe("inbox", vec![Filter::new()])
            .await
            .unwrap();
        assert_eq!(session.publish(&event()).await, Err(Error::BufferFull));
        assert_eq!(session.buffered.len(), MAX_BUFFERED);
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn gift_wrap_round_trip_over_real_websocket() {
    use crate::channels::phantomchat::crypto::{unwrap_nip17, wrap_nip17};
    let recipient =
        Keys::parse("0000000000000000000000000000000000000000000000000000000000000002").unwrap();
    let (wraps, rumor) = wrap_nip17(
        &keys(),
        &recipient.public_key(),
        "scratch encrypted message",
        vec![],
        1_797_863_000_123,
    )
    .unwrap();
    let wrap = wraps[0].clone();
    let (url, worker) = relay(move |mut peer| {
        let subscription = read(&mut peer);
        assert_eq!(subscription[2]["kinds"], json!([1059]));
        let publication = read(&mut peer);
        assert_eq!(publication[1], serde_json::to_value(&wrap).unwrap());
        send(&mut peer, json!(["EVENT", "wraps", wrap]));
        send(&mut peer, json!(["OK", wrap.id.to_hex(), true, ""]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, recipient.clone())
            .await
            .unwrap();
        session
            .subscribe(
                "wraps",
                vec![Filter::new()
                    .kind(Kind::GiftWrap)
                    .pubkey(recipient.public_key())],
            )
            .await
            .unwrap();
        session.publish(&wraps[0]).await.unwrap();
        let Incoming::Event { event, .. } = session.next(Duration::from_secs(1)).await.unwrap()
        else {
            panic!("expected gift wrap");
        };
        assert!(unwrap_nip17(&event, &recipient).unwrap() == rumor);
        session.close().await;
    });
    worker.join().unwrap();
}

/// A relay that keeps talking does not buy itself more time: each wait ends
/// when it would have ended in silence.
#[test]
fn a_chatty_relay_cannot_stretch_a_deadline() {
    let (url, worker) = relay(|mut peer| {
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            let noise = json!(["EVENT", "unknown", {}]).to_string();
            if peer.send(Message::Text(noise.into())).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("the session outlived its deadline");
    });
    runtime().block_on(async {
        let mut session = RelaySession::connect(&url, keys()).await.unwrap();
        let started = Instant::now();
        let quiet = session.next(Duration::from_millis(300)).await;
        assert_eq!(quiet, Err(Error::Timeout));
        assert!(started.elapsed() < Duration::from_millis(900));
        let started = Instant::now();
        assert_eq!(session.publish(&event()).await, Err(Error::Timeout));
        let waited = started.elapsed();
        assert!(waited >= OPERATION_TIMEOUT && waited < Duration::from_millis(3900));
        session.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn deadlines_are_what_they_were() {
    assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(2));
    assert_eq!(OPERATION_TIMEOUT, Duration::from_secs(3));
}
