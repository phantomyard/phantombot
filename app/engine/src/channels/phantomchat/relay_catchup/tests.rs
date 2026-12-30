use super::*;
use nostr::{EventBuilder, Kind, Tag, Timestamp};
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
fn event(kind: Kind, content: &str) -> Event {
    EventBuilder::new(kind, content)
        .tags([Tag::public_key(keys().public_key())])
        .sign_with_keys(
            &Keys::parse("0000000000000000000000000000000000000000000000000000000000000002")
                .unwrap(),
        )
        .unwrap()
}
fn listener() -> (String, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    (format!("ws://{}", listener.local_addr().unwrap()), listener)
}
fn peer(listener: &TcpListener) -> Peer {
    peer_with_timeout(listener, Duration::from_secs(3))
}
fn peer_with_timeout(listener: &TcpListener, timeout: Duration) -> Peer {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return accept(socket).unwrap();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(std::time::Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("{e}"),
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
fn assert_disconnected(socket: &mut Peer) {
    match socket.read() {
        Err(tokio_tungstenite::tungstenite::Error::Io(error)) => {
            assert!(
                !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
                "socket survived until the server read timeout"
            );
        }
        Err(_) => {}
        Ok(frame) => panic!("expected disconnect, got {frame:?}"),
    }
}
fn catchup(relays: Vec<String>, timeout_ms: u64) -> RelayCatchUp {
    RelayCatchUp::with_timing(
        relays,
        keys(),
        Duration::from_millis(5),
        Duration::from_millis(timeout_ms),
    )
    .unwrap()
}
async fn due() {
    tokio::time::sleep(Duration::from_millis(7)).await;
}
fn ok(_: Event) -> std::future::Ready<Result<(), Error>> {
    std::future::ready(Ok(()))
}

#[test]
fn full_filter_dedup_and_all_ingestion_precedes_success() {
    let now = Timestamp::now().as_secs();
    let events = vec![
        event(Kind::GiftWrap, "wrap"),
        event(Kind::Reaction, "+"),
        event(Kind::EventDeletion, "deleted"),
    ];
    let mut urls = Vec::new();
    let mut servers = Vec::new();
    for _ in 0..2 {
        let (url, listener) = listener();
        urls.push(url);
        let emitted = events.clone();
        servers.push(thread::spawn(move || {
            let mut socket = peer(&listener);
            let req = read(&mut socket);
            assert_eq!(
                req,
                json!(["REQ", "catchup", {
                    "kinds": [5,7,1059], "#p": [keys().public_key().to_hex()], "since": now - 90
                }])
            );
            for event in emitted {
                send(&mut socket, json!(["EVENT", "catchup", event]));
            }
            send(&mut socket, json!(["EOSE", "catchup"]));
            let _ = socket.read();
        }));
    }
    urls.push(format!("{}/", urls[0]));
    runtime().block_on(async {
        let mut pull = catchup(urls, 1000);
        due().await;
        let mut received = BTreeSet::new();
        let report = pull
            .poll(now, true, |event: Event| {
                received.insert(event.id);
                async {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    Ok(())
                }
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, events.iter().map(|event| event.id).collect());
        assert_eq!(report.ingested, 3);
        assert_eq!(report.relays.len(), 2);
        assert!(report.complete());
        assert_eq!(pull.last_success(), Some(now));
    });
    for server in servers {
        server.join().unwrap();
    }
}

#[test]
fn cadence_live_gate_close_and_invalid_configuration() {
    runtime().block_on(async {
        for urls in [
            vec![],
            vec!["invalid".into()],
            vec!["ws://localhost".into(); 33],
        ] {
            assert!(matches!(
                RelayCatchUp::new(urls, keys()),
                Err(Error::InvalidRequest)
            ));
        }
        assert!(RelayCatchUp::with_timing(
            vec!["ws://localhost".into()],
            keys(),
            Duration::ZERO,
            PULL_TIMEOUT
        )
        .is_err());
        let (url, listener) = listener();
        let mut pull = catchup(vec![url], 100);
        assert_eq!(pull.poll(0, true, ok).await, None);
        due().await;
        assert_eq!(pull.poll(0, false, ok).await, None);
        pull.close();
        assert_eq!(pull.poll(u64::MAX, true, ok).await, None);
        assert_eq!(pull.last_success(), None);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
}

#[test]
fn partial_relay_failure_is_reported_without_claiming_success() {
    let (good, listener) = listener();
    let (dead, dead_listener) = self::listener();
    drop(dead_listener);
    let expected = event(Kind::Reaction, "+");
    let emitted = expected.clone();
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        read(&mut socket);
        send(&mut socket, json!(["EVENT", "catchup", emitted]));
        send(&mut socket, json!(["EOSE", "catchup"]));
        let _ = socket.read();
    });
    runtime().block_on(async {
        let mut pull = catchup(vec![good, dead], 1000);
        due().await;
        let mut got = Vec::new();
        let report = pull
            .poll(Timestamp::now().as_secs(), true, |event: Event| {
                got.push(event);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, vec![expected]);
        assert_eq!(
            report
                .relays
                .iter()
                .filter(|(_, result)| result.is_ok())
                .count(),
            1
        );
        assert!(!report.complete());
        assert_eq!(pull.last_success(), None);
    });
    server.join().unwrap();
}

#[test]
fn timeout_does_not_advance_success_or_leave_a_socket() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        read(&mut socket);
        send(
            &mut socket,
            json!(["CLOSED", "catchup", "auth-required: sign in"]),
        );
        assert_disconnected(&mut socket);
    });
    runtime().block_on(async {
        let mut pull = catchup(vec![url], 80);
        due().await;
        assert_eq!(pull.poll(0, true, ok).await, Some(Err(Error::Timeout)));
        assert_eq!(pull.last_success(), None);
    });
    server.join().unwrap();
}

#[test]
fn sink_failure_and_stall_cannot_be_recorded_as_success() {
    for stall in [false, true] {
        let (url, listener) = listener();
        let emitted = event(Kind::GiftWrap, "not committed");
        let server = thread::spawn(move || {
            let mut socket = peer(&listener);
            read(&mut socket);
            send(&mut socket, json!(["EVENT", "catchup", emitted]));
            send(&mut socket, json!(["EOSE", "catchup"]));
            let _ = socket.read();
        });
        runtime().block_on(async {
            let mut pull = catchup(vec![url], 100);
            due().await;
            let result = pull
                .poll(Timestamp::now().as_secs(), true, |_| async {
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    Err(Error::Io)
                })
                .await;
            assert_eq!(
                result,
                Some(Err(if stall { Error::Timeout } else { Error::Io }))
            );
            assert_eq!(pull.last_success(), None);
        });
        server.join().unwrap();
    }
}

#[test]
fn cancellation_aborts_owned_workers() {
    let (url, listener) = listener();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        read(&mut socket);
        ready_tx.send(()).unwrap();
        assert_disconnected(&mut socket);
        closed_tx.send(()).unwrap();
    });
    runtime().block_on(async {
        let mut pull = catchup(vec![url], 1000);
        due().await;
        let future = Box::pin(pull.poll(100, true, ok));
        match futures_util::future::select(future, ready_rx).await {
            futures_util::future::Either::Right((ready, pending)) => {
                ready.unwrap();
                drop(pending);
            }
            _ => panic!("pull finished before cancellation"),
        }
        tokio::time::timeout(Duration::from_secs(1), closed_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pull.last_success(), None);
    });
    server.join().unwrap();
}

#[test]
fn later_failure_preserves_success_and_retry_keeps_overlapping_window() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        for (now, success) in [(100, true), (130, false), (145, true)] {
            let mut socket = peer(&listener);
            let req = read(&mut socket);
            assert_eq!(req[2]["since"], now - WINDOW_SECONDS);
            if success {
                send(&mut socket, json!(["EOSE", "catchup"]));
            }
            // Socket drop on the second attempt is a failure, never an EOSE.
        }
    });
    runtime().block_on(async {
        let mut pull = catchup(vec![url], 1000);
        due().await;
        assert!(pull.poll(100, true, ok).await.unwrap().unwrap().complete());
        assert_eq!(pull.last_success(), Some(100));
        due().await;
        assert!(!pull.poll(130, true, ok).await.unwrap().unwrap().complete());
        assert_eq!(pull.last_success(), Some(100));
        due().await;
        assert!(pull.poll(145, true, ok).await.unwrap().unwrap().complete());
        assert_eq!(pull.last_success(), Some(145));
    });
    server.join().unwrap();
}

#[test]
fn auth_required_replays_filter_before_accepting_eose() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        let req = read(&mut socket);
        send(
            &mut socket,
            json!(["CLOSED", "catchup", "auth-required: authenticate"]),
        );
        send(&mut socket, json!(["AUTH", "synthetic challenge"]));
        let auth = read(&mut socket);
        assert_eq!(auth[0], "AUTH");
        let event: Event = serde_json::from_value(auth[1].clone()).unwrap();
        assert!(event.verify().is_ok());
        send(&mut socket, json!(["OK", event.id.to_hex(), true, ""]));
        assert_eq!(read(&mut socket), req);
        send(&mut socket, json!(["EOSE", "catchup"]));
        let _ = socket.read();
    });
    runtime().block_on(async {
        let mut pull = catchup(vec![url], 1000);
        due().await;
        assert!(pull.poll(100, true, ok).await.unwrap().unwrap().complete());
        assert_eq!(pull.last_success(), Some(100));
    });
    server.join().unwrap();
}

#[test]
fn event_flood_is_bounded_and_never_completes_the_pull() {
    let (url, listener) = listener();
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        read(&mut socket);
        for content in ["one", "two", "three"] {
            send(
                &mut socket,
                json!(["EVENT", "catchup", event(Kind::Reaction, content)]),
            );
        }
        send(&mut socket, json!(["EOSE", "catchup"]));
        let _ = socket.read();
    });
    runtime().block_on(async {
        let filter = Filter::new()
            .kind(Kind::Reaction)
            .pubkey(keys().public_key());
        let mut ingested = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            pull(
                &[url],
                &keys(),
                filter,
                &mut |_| {
                    ingested += 1;
                    std::future::ready(Ok(()))
                },
                2,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, Err(Error::BufferFull));
        assert_eq!(ingested, 2);
    });
    server.join().unwrap();
}

#[test]
fn transport_deduplicates_between_reader_and_catchup() {
    use crate::channels::phantomchat::{
        ingress::Inbound,
        transport::{RelayTransport, TransportStep, TransportWake},
    };

    let (url, listener) = listener();
    let reaction = event(Kind::Reaction, "+");
    let now = Timestamp::now().as_secs();
    let worker = thread::spawn(move || {
        let mut reader = peer(&listener);
        let request = read(&mut reader);
        let subscription = request[1].clone();
        assert_eq!(subscription, "inbox");
        let filter = &request[2];
        assert_eq!(filter["#p"], json!([keys().public_key().to_hex()]));
        assert_eq!(filter["since"], now - 120);
        let mut kinds = filter["kinds"].as_array().unwrap().clone();
        kinds.sort_by_key(|kind| kind.as_u64().unwrap());
        assert_eq!(kinds, vec![json!(5), json!(7), json!(1059)]);
        send(
            &mut reader,
            json!(["EVENT", subscription, event(Kind::Reaction, "-")]),
        );
        send(&mut reader, json!(["EOSE", subscription]));
        send(&mut reader, json!(["EVENT", subscription, reaction]));
        let mut pull = peer_with_timeout(&listener, POLL_INTERVAL + Duration::from_secs(3));
        let subscription = read(&mut pull)[1].clone();
        send(&mut pull, json!(["EVENT", subscription, reaction]));
        send(&mut pull, json!(["EOSE", subscription]));
        assert_disconnected(&mut reader);
    });
    runtime().block_on(async {
        let mut transport =
            RelayTransport::start(keys(), vec![url.clone()], vec![url], now).unwrap();
        let TransportWake::Read { notice, live } =
            tokio::time::timeout(Duration::from_secs(2), transport.next())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected inbound relay event before first poll");
        };
        assert!(!live);
        transport
            .ingest(
                notice.result.unwrap(),
                live,
                notice.received_at,
                async |inbound| {
                    assert!(matches!(inbound, Inbound::Reaction { live: false, .. }));
                    Ok(())
                },
            )
            .await
            .unwrap();
        let TransportWake::Read { notice, live } = transport.next().await.unwrap() else {
            panic!("expected EOSE after history");
        };
        assert!(live);
        assert!(matches!(notice.result, Ok(super::Incoming::Eose(_))));
        let mut delivered = 0;
        assert!(matches!(
            transport
                .service_next(async |inbound| {
                    assert!(matches!(inbound, Inbound::Reaction { live: true, .. }));
                    delivered += 1;
                    Ok(())
                })
                .await
                .unwrap(),
            TransportStep::Read { result: Ok(()), .. }
        ));
        let TransportStep::Maintenance { recovery, catchup } = transport
            .service_next(async |_| {
                delivered += 1;
                Ok(())
            })
            .await
            .unwrap()
        else {
            panic!("expected maintenance while the read socket is idle");
        };
        assert!(recovery.unwrap().is_empty());
        let report = catchup.unwrap().unwrap();
        assert!(report.complete());
        assert_eq!(report.ingested, 1);
        assert_eq!(delivered, 1);
        transport.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn profile_lookup_uses_latest_parseable_metadata() {
    let (url, listener) = listener();
    let author = keys();
    let pubkey = author.public_key();
    let sibling = Keys::generate();
    let sibling_key = sibling.public_key();
    let sibling_event =
        EventBuilder::new(Kind::Metadata, r#"{"bot":true,"display_name":"Sibling"}"#)
            .sign_with_keys(&sibling)
            .unwrap();
    let events =
        [(1, r#"{"bot":true}"#), (3, "{"), (2, r#"{"bot":false}"#)].map(|(at, content)| {
            EventBuilder::new(Kind::Metadata, content)
                .custom_created_at(Timestamp::from_secs(at))
                .sign_with_keys(&author)
                .unwrap()
        });
    let server = thread::spawn(move || {
        let mut socket = peer(&listener);
        let req = read(&mut socket);
        assert_eq!(req[2]["kinds"], json!([0]));
        assert_eq!(req[2]["authors"].as_array().unwrap().len(), 2);
        send(&mut socket, json!(["EVENT", req[1], sibling_event]));
        for event in events {
            send(&mut socket, json!(["EVENT", req[1], event]));
        }
        send(&mut socket, json!(["EOSE", req[1]]));
    });
    let pull = catchup(vec![url], 1000);
    let profiles = runtime().block_on(pull.profiles([pubkey, sibling_key]));
    assert_eq!(profiles.len(), 2);
    assert!(!profiles[&pubkey].bot);
    assert!(profiles[&sibling_key].bot);
    assert_eq!(profiles[&sibling_key].name.as_deref(), Some("Sibling"));
    server.join().unwrap();
}
