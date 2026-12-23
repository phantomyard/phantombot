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
        .custom_created_at(nostr::Timestamp::from(1_700_000_000))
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

fn quarantine(pool: &OutboundRelayPool, relay: &str, known: bool) {
    let mut state = pool.state.lock().unwrap();
    let at = now();
    for _ in 0..5 {
        state.health.record(relay, false, at, 1.0);
    }
    if known {
        state.recovery.confirmed(relay, &event().id.to_hex());
    }
}
fn due(pool: &mut OutboundRelayPool) -> u64 {
    let at = now();
    assert!(!pool.offer_probe(at, 1.0).unwrap());
    at + 60_000
}

#[test]
fn recovery_reads_known_exact_id_without_publish_and_releases_drop_quarantine() {
    let target = event();
    let (url, worker) = relay(move |mut peer| {
        assert_eq!(
            read(&mut peer),
            json!(["REQ", "stored", {"ids": [target.id.to_hex()]}])
        );
        send(&mut peer, json!(["EVENT", "stored", target]));
        close(peer);
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url.clone()], keys(), timing()).unwrap();
        quarantine(&pool, &url, true);
        let at = due(&mut pool);
        assert!(!pool.offer_probe(at - 1, 1.0).unwrap());
        assert!(pool.offer_probe(at, 1.0).unwrap());
        assert!(!pool.offer_probe(at + 60_000, 1.0).unwrap());
        let report = pool.probes.join_next().await.unwrap().unwrap();
        assert_eq!(
            report,
            RecoveryReport {
                relay: url,
                event_id: event().id.to_hex(),
                found: true,
                released: true
            }
        );
        let health = pool.health();
        assert!(!health[0].quarantined);
        assert_eq!(health[0].record.dropped, 5);
        assert_eq!(health[0].record.confirmed, 0);
        pool.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn recovery_miss_or_wrong_event_never_releases_or_adds_strikes() {
    for wrong_event in [false, true] {
        let (url, worker) = relay(move |mut peer| {
            assert_eq!(read(&mut peer)[0], "REQ");
            if wrong_event {
                let other = EventBuilder::text_note("wrong id")
                    .sign_with_keys(&keys())
                    .unwrap();
                send(&mut peer, json!(["EVENT", "stored", other]));
            }
            send(&mut peer, json!(["EOSE", "stored"]));
            close(peer);
        });
        runtime().block_on(async {
            let mut pool = OutboundRelayPool::new(vec![url.clone()], keys(), timing()).unwrap();
            quarantine(&pool, &url, true);
            let at = due(&mut pool);
            assert!(pool.offer_probe(at, 1.0).unwrap());
            let report = pool.probes.join_next().await.unwrap().unwrap();
            assert!(!report.found && !report.released);
            assert!(pool.health()[0].quarantined);
            assert_eq!(pool.health()[0].record.dropped, 5);
            assert!(!pool.offer_probe(at + 59_999, 1.0).unwrap());
            pool.close().await;
        });
        worker.join().unwrap();
    }
}

#[test]
fn recovery_does_not_query_unknown_or_slow_relays() {
    runtime().block_on(async {
        let url = "ws://127.0.0.1:1";
        for slow in [false, true] {
            let mut pool = OutboundRelayPool::new(vec![url.into()], keys(), timing()).unwrap();
            if slow {
                let mut state = pool.state.lock().unwrap();
                for _ in 0..5 {
                    state.health.record_accept(url, 3000.0, true, now(), 1.0);
                }
                state.recovery.confirmed(url, &event().id.to_hex());
            } else {
                quarantine(&pool, url, false);
            }
            let at = due(&mut pool);
            assert!(!pool.offer_probe(at, 1.0).unwrap());
            assert!(pool.probes.is_empty());
            pool.close().await;
        }
    });
}

#[test]
fn recovery_timeout_is_bounded_and_next_cadence_can_retry() {
    let (url, worker) = relay(|mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        // A timeout must drop this socket, without waiting for runtime exit.
        assert!(peer.read().is_err());
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url.clone()], keys(), timing()).unwrap();
        quarantine(&pool, &url, true);
        let at = due(&mut pool);
        assert!(pool.offer_probe(at, 1.0).unwrap());
        let report = timeout(Duration::from_secs(1), pool.probes.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!report.found && !report.released);
        assert!(pool.health()[0].quarantined);
        assert!(pool.offer_probe(at + 60_000, 1.0).unwrap());
        pool.close().await;
        assert!(matches!(
            pool.offer_probe(at + 120_000, 1.0),
            Err(Error::Closed)
        ));
    });
    worker.join().unwrap();
}

#[test]
fn recovery_close_cancels_socket_and_drop_clears_unpolled_latch() {
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::channel(1);
    let (url, worker) = relay(move |mut peer| {
        assert_eq!(read(&mut peer)[0], "REQ");
        seen_tx.blocking_send(()).unwrap();
        assert!(peer.read().is_err());
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(
            vec![url.clone()],
            keys(),
            ReadbackTiming {
                timeout: Duration::from_secs(30),
                ..timing()
            },
        )
        .unwrap();
        quarantine(&pool, &url, true);
        let at = due(&mut pool);
        assert!(pool.offer_probe(at, 1.0).unwrap());
        timeout(Duration::from_secs(1), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(1), pool.close()).await.unwrap();
        assert!(pool.probes.is_empty());
        assert!(pool.health()[0].quarantined);
    });
    worker.join().unwrap();
    runtime().block_on(async {
        let mut pool =
            OutboundRelayPool::new(vec!["ws://127.0.0.1:1".into()], keys(), timing()).unwrap();
        quarantine(&pool, "ws://127.0.0.1:1", true);
        let at = due(&mut pool);
        assert!(pool.offer_probe(at, 1.0).unwrap());
        pool.probes.abort_all();
        while pool.probes.join_next().await.is_some() {}
        assert!(pool.offer_probe(at + 60_000, 1.0).unwrap());
        pool.close().await;
    });
}

#[test]
fn recovery_auth_replay_finishes_detached_and_completed_report_applies_backpressure() {
    let target = event();
    let (url, worker) = relay(move |mut peer| {
        let request = read(&mut peer);
        send(
            &mut peer,
            json!(["CLOSED", "stored", "auth-required: login"]),
        );
        send(&mut peer, json!(["AUTH", "recovery-challenge"]));
        let auth = read(&mut peer);
        assert_eq!(auth[0], "AUTH");
        let signed: Event = serde_json::from_value(auth[1].clone()).unwrap();
        signed.verify().unwrap();
        send(&mut peer, json!(["OK", signed.id, true, ""]));
        assert_eq!(read(&mut peer), request);
        send(&mut peer, json!(["EVENT", "stored", target]));
        close(peer);
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(
            vec![url.clone()],
            keys(),
            ReadbackTiming {
                timeout: Duration::from_secs(1),
                ..timing()
            },
        )
        .unwrap();
        quarantine(&pool, &url, true);
        let at = due(&mut pool);
        assert!(pool.offer_probe(at, 1.0).unwrap());
        timeout(Duration::from_secs(2), async {
            while pool.health()[0].quarantined {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        // Re-quarantine before draining: completed jobs must remain bounded.
        quarantine(&pool, &url, true);
        assert!(!pool.offer_probe(at + 60_000, 1.0).unwrap());
        let reports = pool.take_recovery_completed().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].found && reports[0].released);
        assert!(pool.take_recovery_completed().unwrap().is_empty());
        assert!(pool.offer_probe(at + 60_000, 1.0).unwrap());
        pool.close().await;
    });
    worker.join().unwrap();
}

#[test]
fn dropping_pool_cancels_active_recovery_without_releasing_quarantine() {
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::channel(1);
    let (url, worker) = relay(move |mut peer| {
        read(&mut peer);
        seen_tx.blocking_send(()).unwrap();
        assert!(peer.read().is_err());
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url.clone()], keys(), timing()).unwrap();
        quarantine(&pool, &url, true);
        let at = due(&mut pool);
        assert!(pool.offer_probe(at, 1.0).unwrap());
        timeout(Duration::from_secs(1), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let state = pool.state.clone();
        drop(pool);
        // Keep the runtime alive to prove ownership cancellation, rather than
        // relying on its shutdown to clean up the socket/task.
        sleep(Duration::from_millis(20)).await;
        let state = state.lock().unwrap();
        assert!(state.health.is_quarantined(&url, now()));
    });
    worker.join().unwrap();
}

#[test]
fn effective_shutdown_suppresses_reply_retry_after_relay_authentication() {
    let shutdown = AbortSignal::new();
    let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
    let reply = event();
    let reply_id = reply.id.to_hex();
    let (url, worker) = relay(move |mut peer| {
        assert_eq!(read(&mut peer)[0], "EVENT");
        send(
            &mut peer,
            json!(["OK", reply_id, false, "auth-required: login"]),
        );
        send(&mut peer, json!(["AUTH", "test-challenge"]));
        let auth = read(&mut peer);
        assert_eq!(auth[0], "AUTH");
        let auth: Event = serde_json::from_value(auth[1].clone()).unwrap();
        shutdown.abort_with_reason("shutdown");
        send(&mut peer, json!(["OK", auth.id.to_hex(), true, ""]));
        close(peer);
    });

    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
        assert!(!pool.publish_guarded(reply, effective).await.unwrap());
        assert!(pool.flush().await.unwrap()[0].missing.is_empty());
    });
    worker.join().unwrap();
}

#[test]
fn a_long_lived_sender_never_fills_the_pool() {
    runtime().block_on(async {
        let mut pool =
            OutboundRelayPool::new(vec!["ws://127.0.0.1:1".into()], keys(), timing()).unwrap();
        // Finished jobs are cleared, and a burst waits instead of failing.
        for sent in 0..2 * MAX_INFLIGHT + 1 {
            pool.make_room().await;
            assert_eq!(pool.publish(event()).await, Ok(false), "send {sent}");
        }
    });
}

fn wrap() -> Event {
    EventBuilder::new(Kind::GiftWrap, "sealed")
        .tag(nostr::Tag::public_key(Keys::generate().public_key()))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

#[test]
fn a_p2p_receipt_returns_the_send_while_the_relay_is_pending() {
    let (release_tx, release_rx) = blocking::channel();
    let (slow, worker) = relay(move |peer| {
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        stored(peer, true, true);
    });
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![slow], keys(), timing()).unwrap();
        let (link, sent) = P2pLink::answering(true);
        pool.set_direct(link);
        let wrap = wrap();
        let id = wrap.id.to_hex();
        let result = timeout(Duration::from_secs(2), pool.publish(wrap)).await;
        assert_eq!(result.unwrap(), Ok(true));
        assert_eq!(*sent.lock().unwrap(), [id]);
        // The relay copy still goes out.
        release_tx.send(()).unwrap();
        assert_eq!(pool.flush().await.unwrap()[0].accepted.len(), 1);
    });
    worker.join().unwrap();
}

#[test]
fn without_a_p2p_receipt_the_send_waits_for_a_relay() {
    let (url, worker) = relay(|peer| stored(peer, true, true));
    runtime().block_on(async {
        let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
        let (link, sent) = P2pLink::answering(false);
        pool.set_direct(link);
        assert_eq!(pool.publish(wrap()).await, Ok(true));
        assert_eq!(sent.lock().unwrap().len(), 1);
        pool.flush().await.unwrap();
    });
    worker.join().unwrap();
}

#[test]
fn a_p2p_receipt_counts_when_no_relay_takes_the_wrap() {
    runtime().block_on(async {
        for relays in [vec![], vec!["ws://127.0.0.1:1".to_owned()]] {
            for accepted in [true, false] {
                let mut pool = OutboundRelayPool::new(relays.clone(), keys(), timing()).unwrap();
                pool.set_direct(P2pLink::answering(accepted).0);
                assert_eq!(pool.publish(wrap()).await, Ok(accepted));
            }
        }
    });
}

/// Relays that keep only what `keeps` says, and every wrap they were sent.
pub(crate) async fn recording_relay(
    keeps: impl Fn(usize, &Event) -> bool + Send + 'static,
) -> (String, Arc<Mutex<Vec<Event>>>) {
    use futures_util::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::<Event>::new()));
    let log = sent.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut kept = None;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let answer = if request[0] == "EVENT" {
                    let event: Event = serde_json::from_value(request[1].clone()).unwrap();
                    let answer = json!(["OK", event.id.to_hex(), true, ""]);
                    let mut log = log.lock().unwrap();
                    kept = keeps(log.len(), &event).then(|| event.clone());
                    log.push(event);
                    answer
                } else if let Some(event) = &kept {
                    json!(["EVENT", request[1], event])
                } else {
                    json!(["EOSE", request[1]])
                };
                let _ = socket.send(answer.to_string().into()).await;
            }
        }
    });
    (url, sent)
}

/// Send one DM to a relay that keeps what `keeps` says, wait out its retries,
/// and return what the relay was sent, the reader's keys and the counters.
async fn send_dm(
    receipt: Option<bool>,
    keeps: impl Fn(usize, &Event) -> bool + Send + 'static,
) -> (Vec<Event>, V2Context, String) {
    let dir = tempfile::tempdir().unwrap();
    let (url, sent) = recording_relay(keeps).await;
    let mut pool = OutboundRelayPool::new(vec![url], keys(), timing()).unwrap();
    pool.hurry_retries(dir.path());
    if let Some(accepted) = receipt {
        pool.set_direct(P2pLink::answering(accepted).0);
    }
    let reader = Keys::generate();
    let v2 = V2Context::new(keys());
    let (event, rumor) = v2.wrap(&reader.public_key(), "hi", None, 1_000).unwrap();
    let resend = Resend::dm(v2, reader.public_key(), rumor);
    let sending = pool.publish_message(event, AbortSignal::new(), resend);
    assert_eq!(sending.await, Ok(true));
    pool.flush().await.unwrap();
    pool.finish_retries().await;
    let sent = sent.lock().unwrap().clone();
    let read = V2Context::new(reader);
    read.warm(&keys().public_key()).unwrap();
    let counters = std::fs::read_to_string(dir.path().join("counters.json"));
    (sent, read, counters.unwrap_or_default())
}

#[test]
fn a_message_no_relay_kept_is_sent_again_until_one_does() {
    runtime().block_on(async {
        for receipt in [None, Some(false)] {
            let (sent, reader, counters) = send_dm(receipt, |nth, _| nth == 2).await;
            assert_eq!(sent.len(), 3);
            // New to the relay each time, one message to the reader.
            assert_ne!(sent[0].id, sent[1].id);
            let first = reader.unwrap(&sent[0]).unwrap().id;
            assert!(sent.iter().all(|e| reader.unwrap(e).unwrap().id == first));
            assert_eq!(counters, "");
        }
    });
}

#[test]
fn a_message_that_was_kept_or_read_is_sent_once() {
    runtime().block_on(async {
        assert_eq!(send_dm(None, |_, _| true).await.0.len(), 1);
        assert_eq!(send_dm(Some(true), |_, _| false).await.0.len(), 1);
    });
}

#[test]
fn a_message_lost_after_every_retry_is_counted() {
    runtime().block_on(async {
        let (sent, _, counters) = send_dm(None, |_, _| false).await;
        assert_eq!(sent.len(), 1 + RETRY_DELAYS.len());
        let counters: Value = serde_json::from_str(&counters).unwrap();
        assert_eq!(counters, json!({"delivery.lost.dm": 1}));
    });
}

#[test]
fn retries_wait_apart_from_the_queue_and_end_with_the_pool_or_its_signal() {
    runtime().block_on(async {
        let (url, sent) = recording_relay(|_, _| false).await;
        for aborts in [true, false] {
            let mut pool = OutboundRelayPool::new(vec![url.clone()], keys(), timing()).unwrap();
            let signal = AbortSignal::new();
            let resend = Resend {
                label: "dm",
                rewrap: Box::new(|| unreachable!("the pool stopped first")),
            };
            pool.publish_message(event(), signal.clone(), resend)
                .await
                .unwrap();
            // Does not wait out the 8 seconds before the first retry.
            timeout(Duration::from_secs(2), pool.flush())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pool.retries.lock().unwrap().len(), 1);
            let stop = async {
                if aborts {
                    signal.abort();
                    pool.finish_retries().await;
                } else {
                    pool.close().await;
                }
            };
            timeout(Duration::from_secs(2), stop).await.unwrap();
        }
        assert_eq!(sent.lock().unwrap().len(), 2);
    });
}
