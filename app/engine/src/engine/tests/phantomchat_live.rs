//! The application's real listener ([`hosted::listen`]) against a local relay.

use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use nostr::{Event, Keys, Kind, PublicKey, ToBech32};
use tokio_tungstenite::tungstenite::Message;

use super::{
    super::phantomchat::*,
    turns::{fake, home, wait_for, Fake},
    *,
};
use crate::channels::{hosted, phantomchat::crypto::V2Context};

/// One relay: hands out what the phone sends and keeps what it is sent.
#[derive(Default)]
struct Relay {
    to_bot: Mutex<Vec<Event>>,
    sent: Mutex<Vec<Event>>,
    inboxes: AtomicUsize,
    stop: AtomicBool,
}

async fn serve(relay: Arc<Relay>, socket: tokio::net::TcpStream) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(socket).await else {
        return;
    };
    let (mut inbox, mut handed) = (None, 0);
    while !relay.stop.load(Ordering::SeqCst) {
        let next = tokio::time::timeout(Duration::from_millis(5), socket.next()).await;
        match next {
            Ok(Some(Ok(Message::Text(text)))) => {
                let request: Value = serde_json::from_str(&text).unwrap();
                let answer = match request[0].as_str() {
                    Some("EVENT") => {
                        let event: Event = serde_json::from_value(request[1].clone()).unwrap();
                        let answer = json!(["OK", event.id.to_hex(), true, ""]);
                        lock(&relay.sent).push(event);
                        answer
                    }
                    Some("REQ") => {
                        if request[1] == "inbox" {
                            inbox = Some(request[1].clone());
                            relay.inboxes.fetch_add(1, Ordering::SeqCst);
                        }
                        json!(["EOSE", request[1]])
                    }
                    _ => continue,
                };
                let _ = socket.send(answer.to_string().into()).await;
            }
            Ok(Some(Ok(_))) => {}
            Ok(_) => return,
            Err(_) => {
                let Some(inbox) = &inbox else { continue };
                let waiting = lock(&relay.to_bot)[handed..].to_vec();
                handed += waiting.len();
                for event in waiting {
                    let frame = json!(["EVENT", inbox, event]).to_string();
                    let _ = socket.send(frame.into()).await;
                }
            }
        }
    }
}

fn relay() -> (String, Arc<Relay>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = Arc::<Relay>::default();
    let shared = relay.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.unwrap().block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            while !shared.stop.load(Ordering::SeqCst) {
                let next = tokio::time::timeout(Duration::from_millis(50), listener.accept());
                if let Ok(Ok((socket, _))) = next.await {
                    tokio::spawn(serve(shared.clone(), socket));
                }
            }
        });
    });
    (url, relay)
}

struct Phone {
    home: Home,
    relay: Arc<Relay>,
    keys: Keys,
    v2: V2Context,
    bot: PublicKey,
    states: Arc<Mutex<Vec<Value>>>,
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.relay.stop.store(true, Ordering::SeqCst);
    }
}

fn phone(harness: &Arc<Fake>) -> Phone {
    let home = home(&["ana"], &[harness]);
    // A roster the app does not start: only ana runs here.
    let roster = "autostart_personas = [\"ana\", \"bob\"]\n";
    let config = home.dir.path().join("config/phantombot/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, roster).unwrap();
    let states = Arc::<Mutex<Vec<Value>>>::default();
    let seen = states.clone();
    home.engine.host_channels(
        Arc::new(hosted::listen),
        Arc::new(move |_: &str, status: Value| lock(&seen).push(status)),
    );
    let (url, relay) = relay();
    let keys = Keys::generate();
    let ana = home.engine.persona("ana").unwrap();
    let npub = keys.public_key().to_bech32().unwrap();
    // The stored relay is dead: the one given at the start is the one in use.
    let dead = Some(vec!["ws://127.0.0.1:9".to_string()]);
    ana.allow_npub(&npub, dead).unwrap();
    let options = ChannelOptions {
        relays: Some(vec![url]),
        display_name: Some("ana of the app".into()),
    };
    let status = ana.start_channel(options).unwrap();
    assert_eq!(status["state"], "running");
    let bot = PublicKey::parse(status["npub"].as_str().unwrap()).unwrap();
    let v2 = V2Context::new(keys.clone());
    v2.warm(&bot).unwrap();
    wait_for(|| relay.inboxes.load(Ordering::SeqCst) > 0);
    Phone {
        home,
        relay,
        keys,
        v2,
        bot,
        states,
    }
}

impl Phone {
    fn say_as(&self, from: &V2Context, text: &str) {
        let now = crate::js::now_ms() as u64;
        let (event, _) = from.wrap(&self.bot, text, None, now).unwrap();
        lock(&self.relay.to_bot).push(event);
    }
    /// What the phone can read of what the relay was sent.
    fn read(&self) -> Vec<String> {
        let sent = lock(&self.relay.sent).clone();
        let own = self.keys.public_key().to_hex();
        sent.iter()
            .filter_map(|event| self.v2.unwrap(event).ok())
            .filter(|rumor| rumor.pubkey != own)
            .map(|rumor| rumor.content)
            .collect()
    }
}

#[test]
fn the_app_listener_answers_its_principal_and_nobody_else() {
    let bot = Arc::new(fake("native"));
    bot.say(&["hello from the app"]);
    let phone = phone(&bot);

    let stranger = Keys::generate();
    let intruder = V2Context::new(stranger);
    intruder.warm(&phone.bot).unwrap();
    phone.say_as(&intruder, "let me in");
    phone.say_as(&phone.v2, "hi ana");
    wait_for(|| {
        phone
            .read()
            .iter()
            .any(|text| text.contains("hello from the app"))
    });
    assert_eq!(bot.ran(), 1);
    assert!(bot.turn(0).user_message.contains("hi ana"));

    // The turn is in this persona's own memory, not in the computer's install.
    let ana = phone.home.engine.persona("ana").unwrap();
    let found = lock(&bot.extracting).clone();
    for (persona, data) in found {
        assert_eq!(persona.as_deref(), Some("ana"));
        assert!(data.is_some());
    }

    // The profile offers no update, greets nobody and carries the given name.
    wait_for(|| {
        lock(&phone.relay.sent)
            .iter()
            .any(|e| e.kind == Kind::Metadata)
    });
    let sent = lock(&phone.relay.sent).clone();
    let profile = sent.iter().find(|e| e.kind == Kind::Metadata).unwrap();
    let profile: Value = serde_json::from_str(&profile.content).unwrap();
    assert_eq!(profile["name"], "ana of the app");
    assert_eq!(profile["phantombot"]["embedded"], true);
    assert_eq!(profile["phantombot"]["principals"], json!([]));

    let stopping = Instant::now();
    ana.stop_channel();
    assert!(stopping.elapsed() < Duration::from_secs(5));
    let last = lock(&phone.states).last().cloned().unwrap();
    assert_eq!(last["state"], "stopped");
}

#[test]
fn stopping_the_app_listener_cancels_the_turn_it_runs() {
    let bot = Arc::new(Fake {
        hang: true,
        ..fake("native")
    });
    let phone = phone(&bot);
    phone.say_as(&phone.v2, "take your time");
    wait_for(|| bot.ran() == 1);
    let stopping = Instant::now();
    phone.home.engine.persona("ana").unwrap().stop_channel();
    assert!(stopping.elapsed() < Duration::from_secs(5));
}

#[test]
fn the_app_listener_refuses_commands_about_the_process() {
    let bot = Arc::new(fake("native"));
    let phone = phone(&bot);
    for (command, answer) in [
        ("/restart", "/restart isn't available in the app"),
        ("/update", "/update isn't available in the app"),
        ("/model other", "/model isn't available in the app"),
    ] {
        phone.say_as(&phone.v2, command);
        wait_for(|| phone.read().iter().any(|text| text.contains(answer)));
    }
    phone.say_as(&phone.v2, "/status");
    wait_for(|| phone.read().len() > 3);
    assert!(!phone.read().iter().any(|text| text.contains("personas:")));
    assert_eq!(bot.ran(), 0);
}
