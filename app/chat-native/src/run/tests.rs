//! With relays on 127.0.0.1 that are real WebSocket servers, and the real clock.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::{SinkExt, StreamExt};
use nostr::{Event, Filter, SecretKey};
use phantomyard_chat_core::store::Statement;
use phantomyard_chat_core::{Command, Network, State};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::*;

/// What a relay in a test does with everyone who connects.
#[derive(Clone, Copy, PartialEq)]
enum Does {
    Work,
    SendTooMuch,
    SendRubbish,
}

struct Relay {
    url: String,
    connections: Arc<Mutex<usize>>,
    opened: Arc<Mutex<usize>>,
}

type Kept = Arc<Mutex<Vec<Event>>>;

fn relay(does: Does, kept: Kept) -> Relay {
    let (connections, opened) = (
        Arc::<Mutex<usize>>::default(),
        Arc::<Mutex<usize>>::default(),
    );
    let counts = (connections.clone(), opened.clone());
    let url = serve(move |stream| {
        let (kept, (connections, opened)) = (kept.clone(), counts.clone());
        async move {
            *connections.lock().unwrap() += 1;
            *opened.lock().unwrap() += 1;
            let _ = talk(stream, does, kept).await;
            *connections.lock().unwrap() -= 1;
        }
    });
    Relay {
        url: url.replace("http", "wss"),
        connections,
        opened,
    }
}

/// Listens on a thread of its own and gives the address.
fn serve<F: std::future::Future<Output = ()> + Send + 'static>(
    answer: impl Fn(tokio::net::TcpStream) -> F + Send + 'static,
) -> String {
    let (tell, told) = channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tell.send(format!("http://{address}")).unwrap();
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream));
            }
        });
    });
    told.recv().unwrap()
}

async fn talk(stream: tokio::net::TcpStream, does: Does, kept: Kept) -> Option<()> {
    let mut socket = tokio_tungstenite::accept_async(stream).await.ok()?;
    let mut asked: Vec<(String, Vec<Filter>)> = Vec::new();
    let mut known = kept.lock().unwrap().len();
    if does == Does::SendTooMuch {
        let text = "x".repeat(2 * 1024 * 1024);
        let _ = socket.send(Message::Text(text.into())).await;
    }
    if does == Does::SendRubbish {
        for text in [
            "",
            "\0",
            "[",
            "[]",
            "[\"EVENT\"]",
            "[\"OK\",1,2]",
            "{\"a\":[[[[",
        ] {
            let text = Message::Text(text.into());
            socket.send(text).await.ok()?;
        }
        let bytes = Message::Binary(vec![0xff; 1_000].into());
        socket.send(bytes).await.ok()?;
    }
    loop {
        let message = tokio::select! {
            message = socket.next() => message?.ok()?,
            _ = tokio::time::sleep(Duration::from_millis(5)) => {
                let new = kept.lock().unwrap()[known..].to_vec();
                known += new.len();
                for event in new {
                    for (id, filters) in &asked {
                        if filters.iter().any(|f| f.match_event(&event, Default::default())) {
                            let text = json!(["EVENT", id, event]).to_string();
                            socket.send(Message::Text(text.into())).await.ok()?;
                        }
                    }
                }
                continue;
            }
        };
        let Message::Text(text) = message else {
            continue;
        };
        let said: Vec<Value> = serde_json::from_str(&text).unwrap();
        let mut answers = Vec::new();
        match said[0].as_str().unwrap() {
            "REQ" => {
                let id = said[1].as_str().unwrap().to_owned();
                let filter = |f: &Value| serde_json::from_value::<Filter>(f.clone()).unwrap();
                let filters: Vec<_> = said[2..].iter().map(filter).collect();
                for event in kept.lock().unwrap()[..known].iter().rev() {
                    if filters
                        .iter()
                        .any(|f| f.match_event(event, Default::default()))
                    {
                        answers.push(json!(["EVENT", id, event]));
                    }
                }
                answers.push(json!(["EOSE", id]));
                asked.retain(|(old, _)| *old != id);
                asked.push((id, filters));
            }
            "EVENT" => {
                let event: Event = serde_json::from_value(said[1].clone()).unwrap();
                answers.push(json!(["OK", event.id, true, ""]));
                kept.lock().unwrap().push(event);
            }
            _ => {}
        }
        for answer in answers {
            let text = Message::Text(answer.to_string().into());
            socket.send(text).await.ok()?;
        }
    }
}

fn keys(number: u8) -> Keys {
    Keys::new(SecretKey::from_slice(&[number; 32]).unwrap())
}

struct App {
    running: Running,
    changes: Receiver<Change>,
    folder: tempfile::TempDir,
}

const NO_LIST: &str = "http://127.0.0.1:9/relays.json";

fn app(number: u8, relays: &[&Relay], list: &str) -> App {
    let here = || Some(IpAddr::from([127, 0, 0, 1]));
    app_at(number, relays, list, here)
}

fn app_at(
    number: u8,
    relays: &[&Relay],
    list: &str,
    address: impl Fn() -> Option<IpAddr> + Send + 'static,
) -> App {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("account.sqlite");
    let urls: Vec<_> = relays.iter().map(|relay| &*relay.url).collect();
    let (show, changes) = channel();
    let show = move |change| {
        let _ = show.send(change);
    };
    let running = Running::start_at(&file, keys(number), &urls, list, address, show).unwrap();
    App {
        running,
        changes,
        folder,
    }
}

impl App {
    /// Waits for a change, and gives all that came until then.
    fn until(&self, wanted: impl Fn(&Change) -> bool) -> Vec<Change> {
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let change = self.changes.recv_timeout(left);
            seen.push(change.unwrap_or_else(|_| panic!("it did not come after {seen:#?}")));
            if wanted(seen.last().unwrap()) {
                return seen;
            }
        }
    }

    fn knows(&self, other: u8) {
        self.running.tell(Input::Command(Command::AddContact {
            address: keys(other).public_key().to_hex(),
            name: String::new(),
            role: None,
            muted: false,
        }));
    }

    fn send(&self, to: u8, text: &str) {
        let chat = keys(to).public_key().to_hex();
        let text = text.into();
        self.running.tell(Input::Command(Command::Send {
            chat,
            text,
            reply_to: None,
        }));
    }
}

/// The last message in the row of a chat.
fn last(change: &Change) -> Option<&phantomyard_chat_core::Message> {
    match change {
        Change::Chat(chat) => chat.last.as_ref(),
        _ => None,
    }
}

fn is_text(change: &Change, wanted: &str) -> bool {
    last(change).is_some_and(|message| message.text == wanted)
}

fn is_sent(change: &Change) -> bool {
    last(change).is_some_and(|message| message.state >= Some(State::Sent))
}

fn wait_until(what: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !what() {
        assert!(Instant::now() < end, "it did not happen");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn rel_042_two_people_talk_and_stopping_closes_everything() {
    let kept = Kept::default();
    let relays = [Does::Work, Does::Work].map(|does| relay(does, kept.clone()));
    let all = relays.each_ref();
    let [anna, ben] = [1, 2].map(|number| app(number, &all, NO_LIST));
    anna.knows(2);
    ben.knows(1);
    anna.send(2, "Hello");
    ben.until(|change| is_text(change, "Hello"));
    anna.until(is_sent);
    wait_until(|| {
        relays
            .iter()
            .all(|relay| *relay.connections.lock().unwrap() == 2)
    });

    // A last word is written, though there is no time to send it.
    anna.send(2, "Bye");
    let App {
        running, folder, ..
    } = anna;
    drop(running);
    wait_until(|| {
        relays
            .iter()
            .all(|relay| *relay.connections.lock().unwrap() == 1)
    });
    let mut file = crate::Database::open(&folder.path().join("account.sqlite")).unwrap();
    let count = Statement::new("SELECT count(*) FROM message", []);
    assert_eq!(file.run(&[count]).unwrap()[0][0].integer(0), Ok(2));
}

/// SEC-024: and the log says why without saying what.
#[test]
fn rel_011_a_relay_that_sends_too_much_is_closed_and_does_not_stop_the_others() {
    let kept = Kept::default();
    let [good, bad, odd] =
        [Does::Work, Does::SendTooMuch, Does::SendRubbish].map(|does| relay(does, kept.clone()));
    let anna = app(3, &[&good, &bad, &odd], NO_LIST);
    let line = |change: &Change, part: &str| matches!(change, Change::Log(l) if l.contains(part));
    let seen = anna.until(|change| line(change, "it sent too much at once"));
    let private = keys(3).public_key().to_hex();
    assert!(!format!("{seen:?}").contains(&private[..8]));
    wait_until(|| *odd.connections.lock().unwrap() == 1);
    anna.knows(4);
    anna.send(4, "Hello");
    anna.until(is_sent);
    // Rubbish is no reason to leave.
    assert_eq!(*odd.opened.lock().unwrap(), 1);
}

#[test]
fn rel_001_the_published_list_is_taken_over() {
    let kept = Kept::default();
    let [old, new] = [Does::Work, Does::Work].map(|does| relay(does, kept.clone()));
    let body = json!({ "relays": [new.url] }).to_string();
    let list = serve(move |mut stream| {
        let body = body.clone();
        async move {
            let _ = stream.read(&mut [0; 4096]).await;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            let _ = stream.write_all((head + &body).as_bytes()).await;
        }
    });
    let _anna = app(5, &[&old], &list);
    wait_until(|| *new.connections.lock().unwrap() == 1);
    wait_until(|| *old.connections.lock().unwrap() == 0);
}

#[tokio::test]
async fn rel_002_a_list_that_is_too_long_or_moved_is_not_read() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    for (status, length, good) in [
        ("200 OK", 1_000, true),
        ("200 OK", 100_000, false),
        ("404 Not Found", 10, false),
        ("302 Found\r\nlocation: /", 10, false),
    ] {
        let url = serve(move |mut stream| async move {
            let _ = stream.read(&mut [0; 4096]).await;
            let head = format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\n\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all("x".repeat(length).as_bytes()).await;
        });
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        let text = crate::sockets::fetch(&client.build().unwrap(), &url).await;
        assert_eq!(text.is_some(), good, "{status} {length}");
    }
}

/// The device says nothing by itself; the loop sees it within seconds.
#[test]
fn rel_025_the_loop_notices_that_the_network_is_gone_and_back() {
    let relay = relay(Does::Work, Kept::default());
    let online = Arc::new(AtomicBool::new(false));
    let look = online.clone();
    let address = move || {
        look.load(Ordering::Relaxed)
            .then(|| IpAddr::from([127, 0, 0, 1]))
    };
    let anna = app_at(6, &[&relay], NO_LIST, address);
    anna.until(|change| *change == Change::Network(Network::Waiting));
    assert_eq!(*relay.opened.lock().unwrap(), 0);
    online.store(true, Ordering::Relaxed);
    anna.until(|change| *change == Change::Network(Network::Fine));
    assert_eq!(*relay.opened.lock().unwrap(), 1);
}

#[test]
fn rel_020_a_clock_that_jumped_means_that_the_device_slept() {
    let [home, mobile] = [1, 2].map(|n| Some(IpAddr::from([10, 0, 0, n])));
    let from = (1_000_000, home);
    assert!(matches!(happened(from, (1_005_100, home)), Input::Wake));
    assert!(matches!(happened(from, (400_000, home)), Input::Wake));
    assert!(matches!(happened(from, (1_065_000, home)), Input::Woke));
    // REL-023: another network, also without a moment in between.
    let changed = happened(from, (1_005_000, mobile));
    assert!(matches!(changed, Input::Network(true)));
    assert!(matches!(
        happened(from, (1_005_000, None)),
        Input::Network(false)
    ));
}

#[test]
fn sgn_024_a_store_that_has_died_is_told() {
    struct Dead;
    impl Store for Dead {
        fn submit(&mut self, _: u64, _: Vec<Statement>) {}
    }
    let core = Core::new(keys(7), &["wss://relay.test"]).unwrap();
    let (_inputs, told) = unbounded_channel();
    let (answers, stored) = unbounded_channel();
    drop(answers);
    let mut changes = Vec::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let list = NO_LIST.to_owned();
    let show = |change| changes.push(change);
    runtime.block_on(work(core, Dead, told, stored, list, || None, show));
    assert_eq!(changes, [Change::Stopped]);
}
