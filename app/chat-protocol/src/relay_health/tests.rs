use super::*;
use serde_json::{json, Value};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test as test;

fn assert_json_close(actual: &Value, expected: &Value, path: &str) {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            assert!(
                (a - b).abs() <= 1e-9 * b.abs().max(1.0),
                "{path}: {a} != {b}"
            );
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{path}");
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                assert_json_close(a, b, &format!("{path}/{i}"));
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(a.len(), b.len(), "{path}");
            for (key, b) in b {
                assert_json_close(&a[key], b, &format!("{path}/{key}"));
            }
        }
        _ => assert_eq!(actual, expected, "{path}"),
    }
}

fn urls(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn recorded_typescript_health_trace() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/relay-health-ts.json")).unwrap();
    let mut health = RelayHealthTracker::new(urls(&fixture["relays"]));
    for (index, step) in fixture["steps"].as_array().unwrap().iter().enumerate() {
        let op = &step["op"];
        let now = op["now"].as_u64().unwrap();
        let jitter = op["jitter"].as_f64().unwrap();
        let url = op["url"].as_str().unwrap_or("");
        let released = match op["kind"].as_str().unwrap() {
            "record" => {
                health.record(url, op["confirmed"].as_bool().unwrap(), now, jitter);
                Value::Null
            }
            "accept" => {
                health.record_accept(
                    url,
                    op["elapsed"].as_f64().unwrap(),
                    op["accepted"].as_bool().unwrap(),
                    now,
                    jitter,
                );
                Value::Null
            }
            "release" => json!(health.release_from_probe(url, now)),
            "set" => {
                health.set_relays(urls(&op["relays"]));
                Value::Null
            }
            "snapshot" => Value::Null,
            other => panic!("unknown trace op {other}"),
        };
        let actual = json!({"released":released,"targets":health.publish_targets(now),"probes":health.probe_eligible_relays(now),"report":health.report(now)});
        let expected = json!({"released":step["released"],"targets":step["targets"],"probes":step["probes"],"report":step["report"]});
        assert_json_close(&actual, &expected, &index.to_string());
    }
}

fn dropping(health: &mut RelayHealthTracker, url: &str, now: u64) {
    for _ in 0..5 {
        health.record(url, false, now, 1.0);
    }
}

fn setup() -> (RelayHealthTracker, RelayRecovery) {
    let mut h = RelayHealthTracker::new(vec!["a".into(), "b".into(), "c".into(), "d".into()]);
    let mut r = RelayRecovery::default();
    for url in ["a", "b"] {
        h.record(url, true, 1, 1.0);
        r.confirmed(url, &format!("known-{url}"));
        dropping(&mut h, url, 1000);
    }
    (h, r)
}

#[test]
fn writes_keep_read_sockets_and_promote_without_releasing_quarantine() {
    let (h, _) = setup();
    assert_eq!(h.read_targets(), ["a", "b", "c", "d"]);
    assert_eq!(h.publish_targets(1000), ["c", "d", "a"]);
    assert!(h.is_quarantined("a", 1000));
}

#[test]
fn recovery_obeys_cadence_jitter_round_robin_and_inflight_guard() {
    let (mut h, mut r) = setup();
    assert!(r.begin_probe(&h, 1000, 1.25).is_none());
    assert!(r.begin_probe(&h, 75_999, 1.0).is_none());
    assert_eq!(
        r.begin_probe(&h, 76_000, 0.75).unwrap(),
        ProbeRequest {
            relay: "a".into(),
            event_id: "known-a".into()
        }
    );
    assert!(r.begin_probe(&h, 121_000, 1.0).is_none());
    assert!(!r.finish_probe(&mut h, false, 76_000));
    assert!(h.is_quarantined("a", 76_000));
    assert_eq!(r.begin_probe(&h, 121_000, 1.0).unwrap().relay, "b");
    assert!(r.finish_probe(&mut h, true, 121_000));
    assert!(!h.is_quarantined("b", 121_000));
}

#[test]
fn probes_require_a_known_copy_and_never_release_slow_relays() {
    let mut h = RelayHealthTracker::new(vec!["slow".into(), "unknown".into()]);
    let mut r = RelayRecovery::default();
    r.confirmed("slow", "id");
    for _ in 0..5 {
        h.record_accept("slow", 3000.0, true, 1000, 1.0);
    }
    dropping(&mut h, "unknown", 1000);
    assert!(r.begin_probe(&h, 1000, 1.0).is_none());
    assert!(r.begin_probe(&h, 61_000, 1.0).is_none());
    assert!(!h.release_from_probe("slow", 61_000));
    assert!(h.is_quarantined("slow", 61_000));
}

#[test]
fn reload_and_shutdown_cannot_release_an_obsolete_probe() {
    let (mut h, mut r) = setup();
    r.begin_probe(&h, 1000, 1.0);
    assert!(r.begin_probe(&h, 61_000, 1.0).is_some());
    h.set_relays(vec!["b".into()]);
    r.set_relays(h.read_targets());
    assert!(!r.finish_probe(&mut h, true, 61_000));
    assert_eq!(r.begin_probe(&h, 121_000, 1.0).unwrap().relay, "b");
    r.close();
    assert!(!r.finish_probe(&mut h, true, 121_000));
    assert!(r.begin_probe(&h, 181_000, 1.0).is_none());
    assert!(h.is_quarantined("b", 121_000));
}

#[test]
fn confirming_copy_releases_only_dropping_and_rejection_is_not_fast() {
    let (mut h, _) = setup();
    h.record("a", true, 1001, 1.0);
    assert!(!h.is_quarantined("a", 1001));
    for _ in 0..5 {
        h.record_accept("c", 0.0, false, 1000, 1.0);
    }
    h.record("c", true, 1001, 1.0);
    assert!(h.is_quarantined("c", 1001));
    assert!(!h.is_quarantined("c", 181_000));
}
