//! A small world for tests: relays in memory, a clock that only moves when told,
//! fixed random numbers, and any number of devices of any number of accounts.
//! The same test does the same thing every time, without threads or waiting.
//!
//! ```ignore
//! let mut world = World::new();
//! let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
//! world.send(anna, "ben", "Hello");
//! world.settle();
//! assert_eq!(world.shown(ben, "anna"), ["Hello"]);
//! ```
//!
//! Two devices with one name are two devices of one account.
use std::collections::{BTreeMap, VecDeque};

use nostr::filter::MatchEventOptions;
use nostr::secp256k1::rand::{rngs::StdRng, SeedableRng};
use nostr::{Event, Filter, Keys, SecretKey};
use phantomyard_chat_core::store::{Row, Statement, StoreError, Value as Stored};
use phantomyard_chat_core::*;
use phantomyard_chat_native::Database;
use serde_json::{json, Value};
use tempfile::TempDir;

/// 2027-01-01.
const START: u64 = 1_798_761_600_000;

pub fn keys(name: &str) -> Keys {
    let mut secret = [1; 32];
    secret[..name.len()].copy_from_slice(name.as_bytes());
    Keys::new(SecretKey::from_slice(&secret).unwrap())
}

/// The public key of an account, which is also the id of the chat with it.
pub fn id(name: &str) -> String {
    keys(name).public_key().to_hex()
}

/// Change the fields to make it misbehave.
#[derive(Default)]
pub struct Relay {
    pub url: String,
    /// Says no to every event.
    pub refuses: bool,
    /// Says no to envelopes for this account only.
    pub refuses_for: Option<String>,
    /// Stays connected, and does nothing with an event, not even answer.
    pub silent: bool,
    /// Delivers everything twice.
    pub doubles: bool,
    /// Wants to know who is there before it does anything.
    pub asks_sign_in: bool,
    /// Does not accept who that is.
    pub refuses_sign_in: bool,
    /// Every answer and delivery takes this long.
    pub delay_ms: u64,
    pub events: Vec<Event>,
    connections: BTreeMap<usize, Connection>,
    away: bool,
}

#[derive(Default)]
struct Connection {
    signed_in: bool,
    asked: BTreeMap<String, Vec<Filter>>,
}

impl Connection {
    /// The texts that hand over `event`, one for each subscription it is in.
    fn deliver(&self, event: &Event) -> Vec<String> {
        let options = MatchEventOptions::default();
        let wants = |filters: &Vec<Filter>| filters.iter().any(|f| f.match_event(event, options));
        let asked = self.asked.iter().filter(|(_, filters)| wants(filters));
        let text = |(id, _)| json!(["EVENT", id, event]).to_string();
        asked.map(text).collect()
    }
}

impl Relay {
    /// What it sends, and to which device, when `from` says `text`.
    fn hear(&mut self, from: usize, text: &str) -> Vec<(usize, String)> {
        let message: Vec<Value> = serde_json::from_str(text).unwrap();
        let connection = self.connections.get_mut(&from).unwrap();
        let locked = self.asks_sign_in && !connection.signed_in;
        let mut out = Vec::new();
        match message[0].as_str().unwrap() {
            "AUTH" => {
                let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                connection.signed_in =
                    event.verify().is_ok() && event.kind.as_u16() == 22242 && !self.refuses_sign_in;
                out.push((from, json!(["OK", event.id, connection.signed_in, ""])));
            }
            "REQ" if locked => {
                let no = json!(["CLOSED", message[1], "auth-required: who are you?"]);
                out.push((from, no));
            }
            "REQ" => {
                let id = message[1].as_str().unwrap().to_owned();
                let filter = |f: &Value| serde_json::from_value(f.clone()).unwrap();
                let only = Connection {
                    asked: [(id.clone(), message[2..].iter().map(filter).collect())].into(),
                    ..Connection::default()
                };
                for event in &self.events {
                    let texts = only.deliver(event).into_iter();
                    out.extend(texts.map(|t| (from, serde_json::from_str(&t).unwrap())));
                }
                out.push((from, json!(["EOSE", id])));
                connection.asked.extend(only.asked);
            }
            "CLOSE" => {
                connection.asked.remove(message[1].as_str().unwrap());
            }
            "EVENT" if self.silent => {}
            "EVENT" => {
                let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                event.verify().unwrap();
                let to = |name: &String| {
                    let reader = |tag: &nostr::Tag| tag.as_slice() == ["p", &id(name)];
                    event.tags.iter().any(reader)
                };
                let answer = |yes: bool, why: &str| (from, json!(["OK", event.id, yes, why]));
                if locked {
                    out.push(answer(false, "auth-required: who are you?"));
                } else if self.refuses || self.refuses_for.as_ref().is_some_and(to) {
                    out.push(answer(false, "blocked: no"));
                } else {
                    out.push(answer(true, ""));
                    if !self.events.iter().any(|known| known.id == event.id) {
                        self.events.push(event.clone());
                        out.extend(self.live(&event));
                    }
                }
            }
            other => panic!("a relay does not know {other}"),
        }
        out.into_iter().map(|(to, m)| (to, m.to_string())).collect()
    }

    fn live(&self, event: &Event) -> Vec<(usize, Value)> {
        let times = if self.doubles { 2 } else { 1 };
        let mut out = Vec::new();
        for (device, connection) in &self.connections {
            for text in connection.deliver(event) {
                let text: Value = serde_json::from_str(&text).unwrap();
                out.extend(vec![(*device, text); times]);
            }
        }
        out
    }
}

#[derive(Default)]
struct Queue(VecDeque<(u64, Vec<Statement>)>);
impl Store for Queue {
    fn submit(&mut self, ticket: u64, batch: Vec<Statement>) {
        self.0.push_back((ticket, batch));
    }
}

#[derive(Default)]
struct Wire(Vec<(String, String)>);
impl Sockets for Wire {
    fn send(&mut self, relay: &str, text: String) {
        self.0.push((relay.into(), text));
    }
}

struct Time(u64);
impl Clock for Time {
    fn now_ms(&self) -> u64 {
        self.0
    }
}

struct Running {
    keys: Keys,
    file: std::path::PathBuf,
    core: Core,
    database: Database,
    queue: Queue,
    random: StdRng,
    store_is_stuck: bool,
    store_fails: usize,
    changes: Vec<Change>,
    /// What the changes so far add up to on the screen.
    screen: BTreeMap<Place, Message>,
    rows: BTreeMap<String, Chat>,
    clock_off: i64,
    most_changes: usize,
}

/// One text on its way from a relay to a device.
struct Mail {
    relay: usize,
    device: usize,
    text: String,
}

pub struct World {
    pub relays: Vec<Relay>,
    /// Everything devices and relays said to each other, in order.
    pub log: Vec<String>,
    /// Every statement a store ran for its app, in order.
    pub ran: Vec<Statement>,
    now: u64,
    devices: Vec<Running>,
    /// By the time it arrives, then by the order it was sent in.
    mail: BTreeMap<(u64, u64), Mail>,
    count: u64,
    folder: TempDir,
}

impl World {
    pub fn new() -> Self {
        Self::with_relays(1)
    }

    pub fn with_relays(number: usize) -> Self {
        let relay = |n| Relay {
            url: format!("wss://relay{n}.test"),
            ..Relay::default()
        };
        Self {
            relays: (0..number).map(relay).collect(),
            log: Vec::new(),
            ran: Vec::new(),
            now: START,
            devices: Vec::new(),
            mail: BTreeMap::new(),
            count: 0,
            folder: tempfile::tempdir().unwrap(),
        }
    }

    /// Starts a new, empty device of this account and connects it.
    pub fn device(&mut self, name: &str) -> usize {
        self.device_with(keys(name))
    }

    pub fn device_with(&mut self, keys: Keys) -> usize {
        let device = self.devices.len();
        let file = self.folder.path().join(format!("{device}.sqlite"));
        let running = self.run(keys, file);
        self.devices.push(running);
        self.start(device);
        device
    }

    fn run(&mut self, keys: Keys, file: std::path::PathBuf) -> Running {
        let urls: Vec<&str> = self.relays.iter().map(|relay| &*relay.url).collect();
        self.count += 1;
        Running {
            core: Core::new(keys.clone(), &urls).unwrap(),
            keys,
            database: Database::open(&file).unwrap(),
            file,
            queue: Queue::default(),
            random: StdRng::seed_from_u64(self.count),
            store_is_stuck: false,
            store_fails: 0,
            changes: Vec::new(),
            screen: BTreeMap::new(),
            rows: BTreeMap::new(),
            clock_off: 0,
            most_changes: 0,
        }
    }

    fn start(&mut self, device: usize) {
        self.give(device, Input::Start);
        for relay in 0..self.relays.len() {
            self.connect(relay, device);
        }
    }

    /// Stops the app where it stands, and starts it again on the same file. What
    /// the store had not done yet is lost, as in a crash.
    pub fn restart(&mut self, device: usize) {
        for relay in &mut self.relays {
            relay.connections.remove(&device);
        }
        self.mail.retain(|_, mail| mail.device != device);
        let old = &self.devices[device];
        let (keys, file) = (old.keys.clone(), old.file.clone());
        let clock_off = old.clock_off;
        self.devices[device] = self.run(keys, file);
        self.devices[device].clock_off = clock_off;
        self.start(device);
    }

    /// The store takes batches and does not answer, until it is no longer stuck.
    pub fn store_is_stuck(&mut self, device: usize, stuck: bool) {
        self.devices[device].store_is_stuck = stuck;
    }

    /// The next so many batches fail.
    pub fn store_fails(&mut self, device: usize, times: usize) {
        self.devices[device].store_fails = times;
    }

    pub fn fails_left(&self, device: usize) -> usize {
        self.devices[device].store_fails
    }

    pub fn next_wake(&self, device: usize) -> Option<u64> {
        self.devices[device].core.next_wake()
    }

    pub fn relay_goes_away(&mut self, relay: usize) {
        self.relays[relay].away = true;
        self.mail.retain(|_, mail| mail.relay != relay);
        let url = self.relays[relay].url.clone();
        for device in std::mem::take(&mut self.relays[relay].connections).into_keys() {
            self.give(device, Input::Disconnected { relay: url.clone() });
        }
    }

    pub fn relay_comes_back(&mut self, relay: usize) {
        self.relays[relay].away = false;
        for device in 0..self.devices.len() {
            self.connect(relay, device);
        }
    }

    fn connect(&mut self, relay: usize, device: usize) {
        if self.relays[relay].away {
            return;
        }
        let new = Connection::default();
        self.relays[relay].connections.insert(device, new);
        if self.relays[relay].asks_sign_in {
            self.post(relay, device, json!(["AUTH", "prove it"]).to_string());
        }
        let relay = self.relays[relay].url.clone();
        self.give(device, Input::Connected { relay });
    }

    /// Delivers everything the relay has once more, in the same envelopes.
    pub fn replay(&mut self, relay: usize) {
        let events = self.relays[relay].events.clone();
        for event in &events {
            for (device, text) in self.relays[relay].live(event) {
                self.post(relay, device, text.to_string());
            }
        }
    }

    fn post(&mut self, relay: usize, device: usize, text: String) {
        self.count += 1;
        let at = self.now + self.relays[relay].delay_ms;
        let mail = Mail {
            relay,
            device,
            text,
        };
        self.mail.insert((at, self.count), mail);
    }

    pub fn send(&mut self, device: usize, to: &str, text: &str) {
        self.answer(device, to, text, None);
    }

    /// Sends an answer to the message with this id.
    pub fn answer(&mut self, device: usize, to: &str, text: &str, reply_to: Option<&str>) {
        let command = Command::Send {
            chat: id(to),
            text: text.into(),
            reply_to: reply_to.map(str::to_owned),
        };
        self.command(device, command);
    }

    pub fn command(&mut self, device: usize, command: Command) {
        self.give(device, Input::Command(command));
    }

    /// Puts this chat on screen.
    pub fn open(&mut self, device: usize, chat: &str) {
        self.command(device, Command::Open { chat: id(chat) });
    }

    /// Asks for a part of the history and returns what came.
    pub fn page(&mut self, device: usize, chat: &str, page: Page) -> Change {
        self.changes(device);
        let chat = id(chat);
        self.command(device, Command::History { chat, page });
        self.settle();
        let mut changes = self.changes(device);
        assert_eq!(changes.len(), 1, "{changes:?}");
        changes.remove(0)
    }

    /// Makes `name` a contact, as part 4 will, and starts the app again.
    pub fn knows(&mut self, device: usize, name: &str, kind: &str) {
        self.sql(
            device,
            "INSERT INTO contact (id, entry, kind) VALUES (?1, '{}', nullif(?2, ''))",
            &[&id(name), kind],
        );
        self.restart(device);
        self.settle();
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    /// The first relay gets this event from somewhere else.
    pub fn deliver(&mut self, event: Event) {
        for (device, text) in self.relays[0].live(&event) {
            self.post(0, device, text.to_string());
        }
        self.relays[0].events.push(event);
    }

    /// The store works off one batch.
    pub fn step_store(&mut self, device: usize) {
        let running = &mut self.devices[device];
        let (ticket, batch) = running.queue.0.pop_front().unwrap();
        let answer = running.database.run(&batch);
        self.give(device, Input::Stored { ticket, answer });
    }

    /// Another chat was drawn over it.
    pub fn clear_screen(&mut self, device: usize) {
        self.devices[device].screen.clear();
    }

    /// The most changes that came out at one time.
    pub fn most_changes(&self, device: usize) -> usize {
        self.devices[device].most_changes
    }

    /// This device's clock is wrong by so much.
    pub fn clock_is_off(&mut self, device: usize, ms: i64) {
        self.devices[device].clock_off = ms;
    }

    /// The row of this chat as it is on screen now.
    pub fn row(&self, device: usize, chat: &str) -> Option<&Chat> {
        self.devices[device].rows.get(&id(chat))
    }

    /// The chats in the list, from top to bottom.
    pub fn list(&self, device: usize) -> Vec<&str> {
        let mut rows: Vec<&Chat> = self.devices[device].rows.values().collect();
        rows.sort_by_key(|row| row.last.as_ref().map(|m| std::cmp::Reverse(m.written_at)));
        rows.iter().map(|row| &*row.id).collect()
    }

    /// Hands one thing to a device, and what it sends to the relays. What it
    /// stores waits for [`Self::settle`].
    pub fn give(&mut self, device: usize, input: Input) {
        let mut wire = Wire::default();
        let running = &mut self.devices[device];
        let mut out = Outside {
            store: &mut running.queue,
            sockets: &mut wire,
            clock: &Time(self.now.saturating_add_signed(running.clock_off)),
            random: &mut running.random,
        };
        let changes = running.core.handle(input, &mut out);
        running.most_changes = running.most_changes.max(changes.len());
        for change in changes {
            running.show(&change);
            running.changes.push(change);
        }
        for (url, text) in wire.0 {
            self.log
                .push(format!("{} {device} > {url} {text}", self.now));
            let relay = self.relays.iter().position(|r| r.url == url).unwrap();
            if self.relays[relay].connections.contains_key(&device) {
                for (to, text) in self.relays[relay].hear(device, &text) {
                    self.post(relay, to, text);
                }
            }
        }
    }

    /// Lets everything happen that happens without time passing.
    pub fn settle(&mut self) {
        for _ in 0..1_000_000 {
            if !self.step() {
                return;
            }
        }
        panic!("this never comes to rest");
    }

    /// Lets the next thing happen, if there is one: an answer of a store first.
    pub fn step(&mut self) -> bool {
        for device in 0..self.devices.len() {
            let running = &mut self.devices[device];
            if running.store_is_stuck {
                continue;
            }
            if let Some((ticket, batch)) = running.queue.0.pop_front() {
                let answer = if running.store_fails > 0 {
                    running.store_fails -= 1;
                    Err(StoreError("the disk is full".into()))
                } else {
                    self.ran.extend(batch.iter().cloned());
                    running.database.run(&batch)
                };
                self.give(device, Input::Stored { ticket, answer });
                return true;
            }
        }
        if let Some(entry) = self.mail.first_entry().filter(|e| e.key().0 <= self.now) {
            let Mail {
                relay,
                device,
                text,
            } = entry.remove();
            let relay = self.relays[relay].url.clone();
            self.log
                .push(format!("{} {device} < {relay} {text}", self.now));
            self.give(device, Input::Heard { relay, text });
            return true;
        }
        let due = |device: &Running| device.next_wake().is_some_and(|at| at <= self.now);
        if let Some(device) = self.devices.iter().position(due) {
            self.give(device, Input::Wake);
            return true;
        }
        false
    }

    /// Lets time pass, from one thing that happens to the next.
    pub fn wait(&mut self, ms: u64) {
        let end = self.now + ms;
        loop {
            self.settle();
            let mail = self.mail.keys().next().map(|(at, _)| *at);
            let wakes = self.devices.iter().filter_map(Running::next_wake);
            match wakes.chain(mail).min().filter(|at| *at <= end) {
                Some(at) => self.now = at,
                None => break,
            }
        }
        self.now = end;
        self.settle();
    }

    /// The texts that were on screen in the chat with `chat`, or in its row, from top
    /// to bottom.
    pub fn shown(&self, device: usize, chat: &str) -> Vec<&str> {
        let messages = self.messages(device, chat).into_iter();
        messages.map(|message| &*message.text).collect()
    }

    pub fn messages(&self, device: usize, chat: &str) -> Vec<&Message> {
        let all = self.devices[device].screen.values();
        all.filter(|message| message.chat == id(chat)).collect()
    }

    /// What the device showed since this was last asked.
    pub fn changes(&mut self, device: usize) -> Vec<Change> {
        std::mem::take(&mut self.devices[device].changes)
    }

    /// Looks into the store, or changes it behind the app's back.
    pub fn sql(&mut self, device: usize, sql: &'static str, values: &[&str]) -> Vec<Row> {
        let values: Vec<Stored> = values.iter().map(|text| (*text).into()).collect();
        self.run_sql(device, Statement::new(sql, values))
    }

    pub fn run_sql(&mut self, device: usize, statement: Statement) -> Vec<Row> {
        let answer = self.devices[device].database.run(&[statement]);
        answer.unwrap().remove(0)
    }
}

impl Running {
    /// By the world's clock, not by its own.
    fn next_wake(&self) -> Option<u64> {
        let at = self.core.next_wake()?;
        Some(at.saturating_add_signed(-self.clock_off))
    }

    fn show(&mut self, change: &Change) {
        let messages = match change {
            Change::Message(message) => vec![message],
            Change::History { messages, .. } => messages.iter().collect(),
            Change::Chats(chats) => {
                let rows = chats.iter().map(|chat| (chat.id.clone(), chat.clone()));
                self.rows = rows.collect();
                chats.iter().filter_map(|c| c.last.as_ref()).collect()
            }
            Change::Chat(chat) => {
                self.rows.insert(chat.id.clone(), chat.clone());
                chat.last.iter().collect()
            }
            Change::Read { chat } => {
                if let Some(row) = self.rows.get_mut(chat) {
                    row.unread = 0;
                }
                return;
            }
            Change::NotSent { id } => return self.screen.retain(|place, _| place.id != *id),
            Change::Found { .. } | Change::Failed(_) => return,
        };
        for message in messages {
            let place = Place {
                written_at: message.written_at,
                id: message.id.clone(),
            };
            self.screen.insert(place, message.clone());
        }
    }
}
