use super::*;
use nostr::{Event, EventBuilder, Kind};
use serde_json::{json, Value};
use std::{
    net::{TcpListener, TcpStream},
    thread,
};
use tokio_tungstenite::tungstenite::{accept, Message, WebSocket};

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
fn note(text: &str) -> Event {
    EventBuilder::text_note(text)
        .sign_with_keys(&keys())
        .unwrap()
}
fn subs() -> Vec<Subscription> {
    vec![Subscription {
        id: "inbox".into(),
        filters: vec![Filter::new().kind(Kind::TextNote)],
    }]
}
fn timing() -> ReaderTiming {
    ReaderTiming {
        retry_base: Duration::from_millis(10),
        retry_max: Duration::from_millis(80),
        poll: Duration::from_millis(30),
    }
}
fn listener() -> (String, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    (format!("ws://{}", listener.local_addr().unwrap()), listener)
}
fn peer(listener: &TcpListener) -> Peer {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return accept(socket).unwrap();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker never connected"
                );
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("{error}"),
        }
    }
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
async fn next(reader: &mut RelayReader) -> ReadNotice {
    reader.next(Duration::from_secs(3)).await.unwrap()
}

#[test]
fn reconnect_replays_exact_filters_and_delivers_history_before_eose() {
    let (url, listener) = listener();
    let expected = note("offline message");
    let emitted = expected.clone();
    let server = thread::spawn(move || {
        let mut first = peer(&listener);
        let req = read(&mut first);
        first.close(None).unwrap();
        drop(first);
        let mut second = peer(&listener);
        assert_eq!(read(&mut second), req, "reconnect must not advance since");
        send(&mut second, json!(["EVENT", "inbox", emitted]));
        send(&mut second, json!(["EOSE", "inbox"]));
        let _ = second.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(vec![url], keys(), subs(), 8, timing()).unwrap();
        assert_eq!(next(&mut reader).await.result, Err(Error::Closed));
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Event {
                subscription: "inbox".into(),
                event: Box::new(expected)
            })
        );
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
        assert_eq!(
            reader.next(Duration::from_secs(1)).await,
            Err(Error::Closed)
        );
    });
    server.join().unwrap();
}

#[test]
fn bounded_queue_preserves_every_event_and_eose_order() {
    let (url, listener) = listener();
    let expected: Vec<_> = (0..20).map(|i| note(&format!("queued {i}"))).collect();
    let emitted = expected.clone();
    let (sent, received) = tokio::sync::oneshot::channel();
    let server = thread::spawn(move || {
        let mut peer = peer(&listener);
        read(&mut peer);
        for event in emitted {
            send(&mut peer, json!(["EVENT", "inbox", event]));
        }
        send(&mut peer, json!(["EOSE", "inbox"]));
        sent.send(()).unwrap();
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(vec![url], keys(), subs(), 1, timing()).unwrap();
        // Let the socket fill while the consumer deliberately stops draining.
        tokio::time::timeout(Duration::from_secs(3), async {
            received.await.unwrap();
            while reader.notices.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("relay did not fill the notice queue");
        for event in expected {
            assert_eq!(
                next(&mut reader).await.result,
                Ok(Incoming::Event {
                    subscription: "inbox".into(),
                    event: Box::new(event)
                })
            );
        }
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn auth_required_closed_is_forwarded_but_auth_replay_stays_on_same_socket() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut peer = peer(&listener);
        let req = read(&mut peer);
        send(
            &mut peer,
            json!(["CLOSED", "inbox", "auth-required: login"]),
        );
        send(&mut peer, json!(["AUTH", "reader-test"]));
        let auth = read(&mut peer);
        assert_eq!(auth[0], "AUTH");
        let signed: Event = serde_json::from_value(auth[1].clone()).unwrap();
        signed.verify().unwrap();
        send(&mut peer, json!(["OK", signed.id.to_hex(), true, ""]));
        assert_eq!(read(&mut peer), req);
        send(&mut peer, json!(["EOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(vec![url], keys(), subs(), 8, timing()).unwrap();
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Closed("inbox".into()))
        );
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn unanswered_auth_reconnects_without_claiming_catchup_success() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut first = peer(&listener);
        let req = read(&mut first);
        send(&mut first, json!(["AUTH", "no-ack"]));
        assert_eq!(read(&mut first)[0], "AUTH");
        let _ = first.read();
        let mut second = peer(&listener);
        assert_eq!(read(&mut second), req);
        send(&mut second, json!(["EOSE", "inbox"]));
        let _ = second.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(vec![url], keys(), subs(), 8, timing()).unwrap();
        assert_eq!(next(&mut reader).await.result, Err(Error::Timeout));
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn idle_poll_does_not_disconnect_and_normalized_urls_share_worker() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut peer = peer(&listener);
        read(&mut peer);
        thread::sleep(Duration::from_millis(120));
        assert!(listener.accept().is_err(), "duplicate/idle reconnect");
        send(&mut peer, json!(["EOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(
            vec![url.clone(), format!("{url}/")],
            keys(),
            subs(),
            8,
            timing(),
        )
        .unwrap();
        assert_eq!(reader.workers.len(), 1);
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn failed_relay_does_not_block_another_relay_history() {
    let (offline, dead) = listener();
    drop(dead);
    let (online, listener) = listener();
    let server = thread::spawn(move || {
        let mut peer = peer(&listener);
        read(&mut peer);
        send(&mut peer, json!(["EOSE", "inbox"]));
        let _ = peer.read();
    });
    runtime().block_on(async {
        let mut reader = RelayReader::start(
            vec![offline.clone(), online.clone()],
            keys(),
            subs(),
            8,
            timing(),
        )
        .unwrap();
        loop {
            let notice = next(&mut reader).await;
            if notice.relay == online {
                assert_eq!(notice.result, Ok(Incoming::Eose("inbox".into())));
                break;
            }
            assert_eq!(notice.relay, offline);
            assert!(notice.result.is_err());
        }
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn close_and_drop_abort_blocked_queue_sends_and_prevent_reconnect() {
    for explicit_close in [true, false] {
        let (url, listener) = listener();
        let (sent, received) = tokio::sync::oneshot::channel();
        let server = thread::spawn(move || {
            let mut peer = peer(&listener);
            read(&mut peer);
            for i in 0..10 {
                send(
                    &mut peer,
                    json!(["EVENT", "inbox", note(&format!("blocked {i}"))]),
                );
            }
            sent.send(()).unwrap();
            assert!(peer.read().is_err());
            thread::sleep(Duration::from_millis(100));
            assert!(listener.accept().is_err(), "shutdown worker reconnected");
        });
        runtime().block_on(async {
            let mut reader = RelayReader::start(vec![url], keys(), subs(), 1, timing()).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                received.await.unwrap();
                while reader.notices.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("relay did not fill the notice queue");
            if explicit_close {
                reader.close().await;
            }
            drop(reader);
            tokio::time::sleep(Duration::from_millis(140)).await;
        });
        server.join().unwrap();
    }
}

#[test]
fn rejects_invalid_config_before_spawning_any_socket_work() {
    runtime().block_on(async {
        assert!(matches!(
            RelayReader::start(vec!["bad url".into()], keys(), subs(), 1, timing()),
            Err(Error::InvalidRequest)
        ));
        assert!(matches!(
            RelayReader::start(vec![], keys(), subs(), 257, timing()),
            Err(Error::InvalidRequest)
        ));
        assert!(matches!(
            RelayReader::start(vec![], keys(), vec![], 1, timing()),
            Err(Error::InvalidRequest)
        ));
        let mut duplicate = subs();
        duplicate.extend(subs());
        assert!(matches!(
            RelayReader::start(vec![], keys(), duplicate, 1, timing()),
            Err(Error::InvalidRequest)
        ));
        let mut invalid = timing();
        invalid.retry_base = Duration::ZERO;
        assert!(matches!(
            RelayReader::start(vec![], keys(), subs(), 1, invalid),
            Err(Error::InvalidRequest)
        ));
    });
}

#[test]
fn unexpected_worker_panic_surfaces_as_error() {
    runtime().block_on(async {
        let mut reader = RelayReader::start(vec![], keys(), subs(), 1, timing()).unwrap();
        reader
            .workers
            .spawn(async { panic!("synthetic reader task failure") });
        tokio::task::yield_now().await;
        assert_eq!(reader.next(Duration::from_secs(1)).await, Err(Error::Io));
        reader.close().await;
    });
}

#[test]
fn a_refused_subscription_expires_even_while_another_subscription_is_live() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut first = peer(&listener);
        read(&mut first);
        read(&mut first);
        send(&mut first, json!(["CLOSED", "inbox", "restricted: denied"]));
        let start = std::time::Instant::now();
        loop {
            // Traffic on another subscription must not erase the refused one.
            if first
                .send(Message::Text(json!(["EOSE", "other"]).to_string().into()))
                .is_err()
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "refused subscription never retried"
            );
            thread::sleep(Duration::from_millis(40));
        }
        let mut second = peer(&listener);
        read(&mut second);
        read(&mut second);
        send(&mut second, json!(["EOSE", "inbox"]));
        let _ = second.read();
    });
    runtime().block_on(async {
        let mut subscriptions = subs();
        subscriptions.push(Subscription {
            id: "other".into(),
            filters: vec![Filter::new().kind(Kind::Metadata)],
        });
        let mut reader = RelayReader::start(vec![url], keys(), subscriptions, 8, timing()).unwrap();
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Closed("inbox".into()))
        );
        loop {
            let notice = next(&mut reader).await;
            if notice.result == Err(Error::Timeout) {
                break;
            }
            assert_eq!(notice.result, Ok(Incoming::Eose("other".into())));
        }
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn successful_handshakes_without_read_progress_keep_exponential_backoff() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut previous = None;
        for attempt in 0..4 {
            let mut peer = peer(&listener);
            let now = std::time::Instant::now();
            read(&mut peer);
            if let Some(previous) = previous {
                let floor = Duration::from_millis(25 * (1 << (attempt - 1)));
                assert!(
                    now.duration_since(previous) >= floor,
                    "backoff reset on handshake"
                );
            }
            previous = Some(now);
            if attempt < 3 {
                peer.close(None).unwrap();
            } else {
                send(&mut peer, json!(["EOSE", "inbox"]));
                let _ = peer.read();
            }
        }
    });
    runtime().block_on(async {
        let mut policy = timing();
        policy.retry_base = Duration::from_millis(40);
        policy.retry_max = Duration::from_millis(160);
        let mut reader = RelayReader::start(vec![url], keys(), subs(), 8, policy).unwrap();
        for _ in 0..3 {
            assert_eq!(next(&mut reader).await.result, Err(Error::Closed));
        }
        assert_eq!(
            next(&mut reader).await.result,
            Ok(Incoming::Eose("inbox".into()))
        );
        reader.close().await;
    });
    server.join().unwrap();
}

#[test]
fn worker_failure_interrupts_an_idle_read() {
    runtime().block_on(async {
        let (sender, notices) = mpsc::channel(1);
        let mut reader = RelayReader {
            workers: JoinSet::new(),
            notices,
            closed: false,
        };
        let (fail, wait_for_failure) = tokio::sync::oneshot::channel();
        reader.workers.spawn(async move {
            wait_for_failure.await.unwrap();
            panic!("test relay worker failure");
        });
        let mut read = Box::pin(reader.next(Duration::from_secs(30)));
        assert!(matches!(
            futures_util::poll!(&mut read),
            std::task::Poll::Pending
        ));
        fail.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), read)
            .await
            .expect("an idle read should wake when a worker fails");
        assert_eq!(result, Err(Error::Io));
        drop(sender);
    });
}
