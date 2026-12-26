//! The hosted channel's allowlist and lifecycle, with a scripted listener
//! (`tests/engine-phantomchat.test.ts`).

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::Duration,
};

use super::{
    super::{dispatch::*, phantomchat::*},
    turns::{fake, home, wait_for},
    *,
};
use crate::{
    channels::phantomchat::persona_store::{self, tests::fresh, SaveChannel},
    engine_scope::{scoped_data_home, scoped_persona},
    persona::decode_npub_to_hex,
};

const RELAY: &str = "wss://relay.test";

type Start = (String, Vec<String>, Option<String>, Option<String>);

/// Listens until it is aborted.
#[derive(Default)]
struct Relay {
    /// Display name, relays, scoped persona and data dir of each start.
    seen: Mutex<Vec<Start>>,
    refuse_next: AtomicBool,
    /// Fails, or panics, while it runs.
    fail: AtomicBool,
    panic: AtomicBool,
    ended: Mutex<usize>,
}

struct Phone {
    home: Home,
    relay: Arc<Relay>,
    states: Arc<Mutex<Vec<Value>>>,
}

fn listener(relay: &Arc<Relay>) -> ChannelListener {
    let relay = relay.clone();
    Arc::new(move |spec, signal, ready| {
        if relay.refuse_next.swap(false, Ordering::SeqCst) {
            return Err("relays refused".into());
        }
        let start = (
            spec.display_name,
            spec.relays,
            scoped_persona(),
            scoped_data_home(),
        );
        lock(&relay.seen).push(start);
        ready();
        while !signal.is_aborted() {
            if relay.fail.swap(false, Ordering::SeqCst) {
                return Err("relay died".into());
            }
            assert!(!relay.panic.swap(false, Ordering::SeqCst), "scripted");
            thread::sleep(Duration::from_millis(2));
        }
        *lock(&relay.ended) += 1;
        // Being cut off is no failure.
        Err("aborted".into())
    })
}

fn phone() -> Phone {
    let home = home(&["ana"], &[&Arc::new(fake("native"))]);
    let (relay, states) = (Arc::<Relay>::default(), Arc::<Mutex<Vec<Value>>>::default());
    let seen = states.clone();
    let on_status = Arc::new(move |persona: &str, status: Value| {
        assert_eq!(persona, "ana");
        lock(&seen).push(status);
    });
    home.engine.host_channels(listener(&relay), on_status);
    Phone {
        home,
        relay,
        states,
    }
}

impl Phone {
    fn ana(&self) -> Persona<'_> {
        self.home.engine.persona("ana").unwrap()
    }
    fn allow(&self, npub: &str) -> Value {
        let relays = Some(vec![RELAY.to_string()]);
        self.ana().allow_npub(npub, relays).unwrap()
    }
    fn start(&self) -> Result<Value> {
        self.ana().start_channel(ChannelOptions::default())
    }
    fn state(&self) -> Value {
        self.ana().channel_status()["state"].clone()
    }
    fn starts(&self) -> usize {
        lock(&self.relay.seen).len()
    }
    fn ended(&self) -> usize {
        *lock(&self.relay.ended)
    }
}

#[test]
fn info_never_mints_and_the_last_npub_stays() {
    let phone = phone();
    let ana = phone.ana();
    let none = json!({"npub": null, "configured": false, "allowedNpubs": []});
    assert_eq!(ana.channel_info().unwrap(), none);
    assert!(!phone.home.file("ana", "identity.json").exists());

    let (owner, other) = (fresh().npub, fresh().npub);
    let first = phone.allow(&owner);
    let npub = first["npub"].clone();
    assert_eq!(
        first,
        json!({"npub": npub, "added": true, "restart": "none"})
    );
    let again = ana.allow_npub(&owner, None).unwrap();
    assert_eq!(
        again,
        json!({"npub": npub, "added": false, "restart": "none"})
    );
    ana.allow_npub(&other, None).unwrap();
    assert_eq!(
        ana.channel_info().unwrap(),
        json!({"npub": npub, "configured": true, "allowedNpubs": [owner, other]})
    );

    for removed in [true, false] {
        let answer = ana.disallow_npub(&other).unwrap();
        assert_eq!(answer, json!({"removed": removed, "restart": "none"}));
    }
    let code = |r: Result<Value>| r.unwrap_err().code;
    let bad = EngineErrorCode::InvalidArgument;
    assert_eq!(code(ana.disallow_npub(&owner)), bad);
    assert_eq!(code(ana.disallow_npub("npub1nope")), bad);
    assert_eq!(code(ana.allow_npub("npub1nope", None)), bad);
    let hex = decode_npub_to_hex(&owner).unwrap();
    assert_eq!(code(ana.allow_npub(&hex, None)), bad);
    for relays in [vec![], vec!["https://x"], vec!["wss://a wss://b"]] {
        let relays = relays.into_iter().map(str::to_owned).collect();
        assert_eq!(code(ana.allow_npub(&other, Some(relays))), bad);
    }
    let raw = fs::read_to_string(phone.home.file("ana", "phantomchat.json")).unwrap();
    let file: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(file, json!({"allowed_npubs": [owner], "relays": [RELAY]}));
}

#[test]
fn an_open_bot_does_not_start() {
    let phone = phone();
    let refused = || {
        let e = phone.start().unwrap_err();
        assert_eq!(e.code, EngineErrorCode::NotConfigured);
        let status = json!({"state": "failed", "error": e.message});
        assert_eq!(phone.ana().channel_status(), status);
        e.message
    };
    assert!(refused().contains("has no PhantomChat allowlist"));
    let open = SaveChannel {
        nsec: fresh().nsec,
        relays: vec![RELAY.into()],
        tofu: Some(true),
        ..Default::default()
    };
    persona_store::save(&phone.home.file("ana", ""), &open).unwrap();
    assert!(refused().contains("has an empty PhantomChat allowlist"));
    assert_eq!(phone.starts(), 0);
    phone.ana().stop_channel();
    assert_eq!(phone.state(), "stopped");
}

#[test]
fn a_channel_runs_once_in_its_scope_and_reports_each_state() {
    let phone = phone();
    let npub = phone.allow(&fresh().npub)["npub"].clone();
    let running = json!({"npub": npub, "state": "running", "relays": 1});
    assert_eq!(phone.start().unwrap(), running);
    assert_eq!(phone.start().unwrap(), running);
    let data = phone.home.dir.path().join("data");
    let scope = (
        "Ana".to_string(),
        vec![RELAY.to_string()],
        Some("ana".to_string()),
        Some(data.to_string_lossy().into_owned()),
    );
    assert_eq!(*lock(&phone.relay.seen), [scope]);

    phone.ana().stop_channel();
    assert_eq!(phone.ended(), 1);
    phone.ana().stop_channel();
    let stopped = json!({"npub": npub, "state": "stopped"});
    let states = [json!({"state": "starting"}), running, stopped];
    assert_eq!(*lock(&phone.states), states);
}

#[test]
fn a_change_restarts_a_running_channel_with_its_own_options() {
    let phone = phone();
    let ana = phone.ana();
    let second = fresh().npub;
    phone.allow(&fresh().npub);
    let options = ChannelOptions {
        relays: Some(vec!["ws://own.test".into()]),
        display_name: Some(" Ana B ".into()),
    };
    ana.start_channel(options).unwrap();
    assert_eq!(phone.allow(&second)["restart"], "restarted");
    assert_eq!(phone.allow(&second)["restart"], "none");
    assert_eq!(ana.disallow_npub(&second).unwrap()["restart"], "restarted");
    let settings = json!({"embeddings": {"provider": "none"}});
    phone.home.configure("ana", settings).unwrap();
    assert_eq!((phone.starts(), phone.ended()), (4, 3));
    assert_eq!(phone.state(), "running");
    for (name, relays, ..) in lock(&phone.relay.seen).iter() {
        assert_eq!(
            (name.as_str(), relays[0].as_str()),
            ("Ana B", "ws://own.test")
        );
    }
}

#[test]
fn a_failed_restart_is_an_answer_and_keeps_the_change() {
    let phone = phone();
    let second = fresh().npub;
    phone.allow(&fresh().npub);
    phone.start().unwrap();
    phone.relay.refuse_next.store(true, Ordering::SeqCst);
    let answer = phone.allow(&second);
    assert_eq!(answer["added"], true);
    assert_eq!(answer["restart"], "failed");
    assert_eq!(answer["error"], "relays refused");
    assert_eq!(phone.state(), "failed");
    let info = phone.ana().channel_info().unwrap();
    assert_eq!(info["allowedNpubs"][1], json!(second));
    // It is not running, so there is nothing to restart.
    let answer = phone.ana().disallow_npub(&second).unwrap();
    assert_eq!(answer, json!({"removed": true, "restart": "none"}));
    assert_eq!(phone.start().unwrap()["state"], "running");
}

#[test]
fn a_channel_that_dies_says_so_and_can_start_again() {
    let phone = phone();
    phone.allow(&fresh().npub);
    for (flag, error) in [
        (&phone.relay.fail, "relay died"),
        (&phone.relay.panic, "the channel stopped unexpectedly"),
    ] {
        phone.start().unwrap();
        flag.store(true, Ordering::SeqCst);
        wait_for(|| phone.state() == "failed");
        assert_eq!(phone.ana().channel_status()["error"], error);
    }
    assert_eq!(phone.start().unwrap()["state"], "running");
}

#[test]
fn delete_and_close_end_the_channel() {
    let phone = phone();
    phone.allow(&fresh().npub);
    phone.start().unwrap();
    assert!(phone.home.engine.delete_persona("ana").unwrap());
    assert_eq!(phone.ended(), 1);
    assert_eq!(lock(&phone.states).last().unwrap()["state"], "stopped");

    phone
        .home
        .engine
        .create_persona("ana", &Map::new())
        .unwrap();
    phone.allow(&fresh().npub);
    phone.start().unwrap();
    let ana = phone.ana();
    phone.home.engine.close();
    assert_eq!(phone.ended(), 2);
    let e = ana.start_channel(ChannelOptions::default()).unwrap_err();
    assert_eq!(e.code, EngineErrorCode::EngineClosed);
}

#[tokio::test]
async fn the_page_starts_channels_and_hears_their_states() {
    let Home { dir: _dir, engine } = home(&["ana", "bob"], &[&Arc::new(fake("native"))]);
    let events: Arc<Mutex<Vec<HostEvent>>> = Arc::default();
    let seen = events.clone();
    let emit: Emit = Arc::new(move |event| lock(&seen).push(event));
    let host = Dispatcher::new(engine, json!({}), emit, None);
    let owner = fresh();
    let allow = json!({"persona": "ana", "npub": owner.npub, "relays": [RELAY]});
    host.call("persona.phantomchat.allow", allow).await.unwrap();

    let start = json!({"persona": "ana"});
    let start = || host.call("persona.phantomchat.start", start.clone());
    let e = start().await.unwrap_err();
    assert_eq!(e.code, "not_configured", "no listener yet");

    let relay = Arc::<Relay>::default();
    host.host_channels(listener(&relay));
    // Bob has no allowlist, so only Ana starts.
    host.autostart_channels().await;
    assert_eq!(lock(&relay.seen).len(), 1);
    assert_eq!(start().await.unwrap()["state"], "running");
    let ana = json!({"persona": "ana"});
    let status = host.call("persona.phantomchat.status", ana.clone());
    assert_eq!(status.await.unwrap()["state"], "running");
    let stopped = host.call("persona.phantomchat.stop", ana).await;
    assert_eq!(stopped.unwrap(), Value::Null);
    let states: Vec<Value> = lock(&events)
        .iter()
        .map(|event| match event {
            HostEvent::Channel { persona, data } if persona == "ana" => data["state"].clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(states, ["starting", "running", "stopped"]);

    let many = vec!["wss://a"; 33];
    for (params, message) in [
        // A secret key never gets past the door.
        (json!({"npub": owner.nsec}), "npub must be an npub1… key"),
        (
            json!({"npub": owner.npub, "relays": many}),
            "relays must be a list of strings",
        ),
        (
            json!({"npub": owner.npub, "relays": [1]}),
            "relays must be a list of strings",
        ),
    ] {
        let mut params = params;
        params["persona"] = json!("ana");
        let e = host.call("persona.phantomchat.allow", params).await;
        let e = e.unwrap_err();
        assert_eq!(
            (e.code.as_str(), &*e.message),
            ("invalid_argument", message)
        );
    }
    host.close().await;
}
