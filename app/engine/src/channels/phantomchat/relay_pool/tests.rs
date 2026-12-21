use super::*;
use nostr::{EventBuilder, Kind};
use serde_json::{json, Value};
use std::{
    net::{TcpListener, TcpStream},
    sync::mpsc as blocking,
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
fn event() -> Event {
    EventBuilder::text_note("outbound pool synthetic fixture")
        .sign_with_keys(&keys())
        .unwrap()
}
fn timing() -> ReadbackTiming {
    ReadbackTiming {
        settle: Duration::ZERO,
        timeout: Duration::from_millis(100),
    }
}
fn read(peer: &mut Peer) -> Value {
    let Message::Text(text) = peer.read().unwrap() else {
        panic!("expected text")
    };
    serde_json::from_str(&text).unwrap()
}
fn send(peer: &mut Peer, value: Value) {
    peer.send(Message::Text(value.to_string().into())).unwrap();
}
fn relay(f: impl FnOnce(Peer) + Send + 'static) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    (
        url,
        thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            f(accept(socket).unwrap());
        }),
    )
}
fn close(mut peer: Peer) {
    assert!(matches!(peer.read().unwrap(), Message::Close(_)));
    let _ = peer.flush();
}
fn stored(mut peer: Peer, accepted: bool, found: bool) {
    let publication = read(&mut peer);
    assert_eq!(publication[0], "EVENT");
    let event: Event = serde_json::from_value(publication[1].clone()).unwrap();
    send(&mut peer, json!(["OK", event.id.to_hex(), accepted, ""]));
    let request = read(&mut peer);
    assert_eq!(
        request,
        json!(["REQ", "stored", {"ids": [event.id.to_hex()]}])
    );
    if found {
        send(&mut peer, json!(["EVENT", "stored", event]));
    } else {
        send(&mut peer, json!(["EOSE", "stored"]));
    }
    close(peer);
}

#[test]
fn first_ack_returns_before_slow_peer_and_background_redundancy_reaches_quorum() {
    let (release_tx, release_rx) = blocking::channel();
    let (slow, worker1) = relay(move |peer| {
        // A sequential fan-out or waiting for the slowest ACK deadlocks/fails
        // this bounded gate: the caller releases it only AFTER publish returns.
        release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        stored(peer, true, true);
    });
    let (fast, worker2) = relay(|peer| stored(peer, true, true));
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![slow, fast], keys(), timing()).unwrap();
        assert!(timeout(Duration::from_secs(1), pool.publish(event()))
            .await
            .unwrap()
            .unwrap());
        release_tx.send(()).unwrap();
        let reports = pool.flush().await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].accepted.len(), 2);
        assert!(reports[0].meets_quorum());
        assert!(reports[0].missing.is_empty());
        assert!(pool.health().iter().all(|r| r.record.confirmed == 1));
        pool.close().await;
    });
    worker1.join().unwrap();
    worker2.join().unwrap();
}

#[test]
fn ack_without_storage_is_a_drop_and_one_stored_copy_is_below_quorum() {
    let (dropper, a) = relay(|peer| stored(peer, true, false));
    let (keeper, b) = relay(|peer| stored(peer, true, true));
    runtime().block_on(async {
        let mut pool =
            OutboundRelayPool::new(vec![dropper.clone(), keeper.clone()], keys(), timing())
                .unwrap();
        assert!(pool.publish(event()).await.unwrap());
        let reports = pool.flush().await.unwrap();
        assert_eq!(reports[0].accepted.len(), 2);
        assert_eq!(reports[0].confirmed, Some(vec![keeper.clone()]));
        assert_eq!(reports[0].missing, vec![dropper.clone()]);
        assert!(!reports[0].meets_quorum());
        let health = pool.health();
        assert_eq!(
            health
                .iter()
                .find(|r| r.relay == dropper)
                .unwrap()
                .record
                .dropped,
            1
        );
        assert_eq!(
            health
                .iter()
                .find(|r| r.relay == keeper)
                .unwrap()
                .record
                .confirmed,
            1
        );
    });
    a.join().unwrap();
    b.join().unwrap();
}

#[test]
fn all_rejected_is_false_but_existing_storage_is_still_checked() {
    let (url, worker) = relay(|peer| stored(peer, false, true));
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
        assert!(!pool.publish(event()).await.unwrap());
        let reports = pool.flush().await.unwrap();
        assert!(reports[0].accepted.is_empty());
        assert_eq!(reports[0].confirmed.as_ref().unwrap().len(), 1);
    });
    worker.join().unwrap();
}

#[test]
fn ephemeral_events_skip_readback_and_storage_health() {
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
        close(peer); // Any REQ here is a protocol failure.
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
        let ephemeral = EventBuilder::new(Kind::from(20001), "typing")
            .sign_with_keys(&keys())
            .unwrap();
        assert!(pool.publish(ephemeral).await.unwrap());
        let reports = pool.flush().await.unwrap();
        assert_eq!(reports[0].confirmed, None);
        assert!(!reports[0].meets_quorum());
        assert!(reports[0].missing.is_empty());
        assert_eq!(pool.health()[0].record.dropped, 0);
        assert_eq!(pool.health()[0].record.confirmed, 0);
    });
    worker.join().unwrap();
}

#[test]
fn readback_deadline_bounds_malformed_stream_and_close_cancels_settle_without_strikes() {
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
        assert_eq!(read(&mut peer)[0], "REQ");
        send(&mut peer, json!(["NOTICE", "no event"]));
        close(peer);
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
        assert!(pool.publish(event()).await.unwrap());
        let reports = timeout(Duration::from_secs(1), pool.flush())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reports[0].missing.len(), 1);
    });
    worker.join().unwrap();
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
        // Cancellation drops the socket; no readback/reconnect after teardown.
        assert!(peer.read().is_err());
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(
            vec![url],
            keys(),
            ReadbackTiming {
                settle: Duration::from_secs(30),
                ..timing()
            },
        )
        .unwrap();
        assert!(pool.publish(event()).await.unwrap());
        timeout(Duration::from_millis(100), pool.close())
            .await
            .unwrap();
        assert_eq!(pool.health()[0].record.dropped, 0);
        assert!(pool.flush().await.unwrap().is_empty());
        assert_eq!(pool.publish(event()).await, Err(Error::Closed));
    });
    worker.join().unwrap();
}

#[test]
fn validates_targets_deduplicates_and_empty_pool_finishes() {
    assert!(OutboundRelayPool::new(vec!["https://example.com".into()], keys(), timing()).is_err());
    assert!(OutboundRelayPool::new(vec!["ws://localhost".into(); 33], keys(), timing()).is_err());
    runtime().block_on(async {
        let mut empty = OutboundRelayPool::new(vec![], keys(), timing()).unwrap();
        assert!(!empty.publish(event()).await.unwrap());
        let pool = OutboundRelayPool::new(
            vec!["ws://localhost/".into(), "ws://localhost".into()],
            keys(),
            timing(),
        )
        .unwrap();
        assert_eq!(pool.health().len(), 1);
    });
}

#[test]
fn readback_auth_closed_replays_and_background_finishes_without_flush() {
    let (url, worker) = relay(|mut peer| {
        let publication = read(&mut peer);
        send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
        let request = read(&mut peer);
        send(
            &mut peer,
            json!(["CLOSED", "stored", "auth-required: login"]),
        );
        send(&mut peer, json!(["AUTH", "readback-challenge"]));
        let auth = read(&mut peer);
        assert_eq!(auth[0], "AUTH");
        send(&mut peer, json!(["OK", auth[1]["id"], true, ""]));
        assert_eq!(read(&mut peer), request);
        send(&mut peer, json!(["EVENT", "stored", publication[1]]));
        close(peer);
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(
            vec![url],
            keys(),
            ReadbackTiming {
                timeout: Duration::from_secs(1),
                ..timing()
            },
        )
        .unwrap();
        assert!(pool.publish(event()).await.unwrap());
        // No flush drives this work: the owned task keeps running after send.
        let report = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(report) = pool.take_completed().unwrap().pop() {
                    break report;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(report.confirmed.as_ref().unwrap().len(), 1);
        assert_eq!(pool.health()[0].record.confirmed, 1);
    });
    worker.join().unwrap();
}

#[test]
fn background_task_failure_is_surfaced_instead_of_losing_delivery_report() {
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![], keys(), timing()).unwrap();
        pool.jobs
            .spawn(async { panic!("synthetic background failure") });
        assert_eq!(pool.flush().await, Err(Error::Io));
    });
}

#[test]
fn full_background_queue_refuses_more_network_work_and_close_drains_all_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut peers = Vec::new();
        for _ in 0..MAX_INFLIGHT {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut peer = accept(socket).unwrap();
            let publication = read(&mut peer);
            send(&mut peer, json!(["OK", publication[1]["id"], true, ""]));
            peers.push(peer);
        }
        for mut peer in peers {
            assert!(peer.read().is_err());
        }
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(
            vec![url],
            keys(),
            ReadbackTiming {
                settle: Duration::from_secs(30),
                ..timing()
            },
        )
        .unwrap();
        for _ in 0..MAX_INFLIGHT {
            assert!(pool.publish(event()).await.unwrap());
        }
        assert_eq!(pool.publish(event()).await, Err(Error::BufferFull));
        pool.close().await;
        assert_eq!(pool.health()[0].record.dropped, 0);
        assert!(pool.flush().await.unwrap().is_empty());
    });
    worker.join().unwrap();
}
