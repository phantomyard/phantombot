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
    /// Gives what it has and never says that this was all.
    pub never_ends: bool,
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
    /// The answer to an event takes this much longer.
    pub slow_yes_ms: u64,
    /// Refuses every connection.
    pub away: bool,
    /// Nothing gets through any more, and nobody is told.
    pub dark: bool,
    /// Accepts a connection and ends it.
    pub hangs_up: bool,
    /// Says yes to every event and throws it away.
    pub forgets: bool,
    /// Keeps an event without telling who listens.
    pub announces_nothing: bool,
    /// Ends the live feed as soon as it is asked for.
    pub ends_feed: bool,
    /// The most stored events it gives for one question.
    pub page: Option<usize>,
    /// The same when it is asked for more than 500, if that is different.
    pub large_page: Option<usize>,
    /// And then it leaves out so many of the newest.
    pub large_skips: usize,
    /// Accepting a connection takes this long.
    pub slow_connect_ms: u64,
    /// What it does when it is asked for more than 500: it says no, or nothing.
    pub no_more_than_500: Option<&'static str>,
    /// When a device tried to connect, and which.
    pub attempts: Vec<(u64, usize)>,
    /// How many stored events it gave.
    pub fetched: usize,
    pub events: Vec<Event>,
    connections: BTreeMap<usize, Connection>,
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
            "REQ" if self.ends_feed && message[1] == "inbox" => {
                out.push((from, json!(["CLOSED", message[1], "error: too busy"])));
            }
            "REQ"
                if self.no_more_than_500.is_some() && message[2]["limit"].as_u64() > Some(500) =>
            {
                if self.no_more_than_500 == Some("no") {
                    out.push((from, json!(["CLOSED", message[1], "error: limit"])));
                }
            }
            "REQ" => {
                let id = message[1].as_str().unwrap().to_owned();
                let filter = |f: &Value| serde_json::from_value(f.clone()).unwrap();
                let filters: Vec<Filter> = message[2..].iter().map(filter).collect();
                let limit = filters[0].limit.unwrap_or(usize::MAX);
                let large = limit > 500;
                let page = self.large_page.filter(|_| large).or(self.page);
                let page = page.unwrap_or(usize::MAX);
                let skips = if large { self.large_skips } else { 0 };
                let only = Connection {
                    asked: [(id.clone(), filters)].into(),
                    ..Connection::default()
                };
                // The newest, newest first.
                let mut events: Vec<&Event> = self.events.iter().collect();
                events.sort_by_key(|event| std::cmp::Reverse(event.created_at));
                let found = events.iter().flat_map(|event| only.deliver(event));
                for text in found.skip(skips).take(limit.min(page)) {
                    out.push((from, serde_json::from_str(&text).unwrap()));
                    self.fetched += 1;
                }
                if !self.never_ends {
                    out.push((from, json!(["EOSE", id])));
                }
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
                    if !self.forgets && !self.events.iter().any(|known| known.id == event.id) {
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
        if self.announces_nothing {
            return Vec::new();
        }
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
struct Wire(Vec<(String, Call)>);
enum Call {
    Open,
    Close,
    Send(String),
}
impl Sockets for Wire {
    fn open(&mut self, relay: &str) {
        self.0.push((relay.into(), Call::Open));
    }
    fn close(&mut self, relay: &str) {
        self.0.push((relay.into(), Call::Close));
    }
    fn send(&mut self, relay: &str, text: String) {
        self.0.push((relay.into(), Call::Send(text)));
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
    networks: Vec<Network>,
    notes: Vec<String>,
    people: Vec<Person>,
    /// What the changes so far add up to on the screen.
    screen: BTreeMap<Place, Message>,
    rows: BTreeMap<String, Chat>,
    clock_off: i64,
    most_changes: usize,
}

/// Something on its way from a relay to a device.
struct Mail {
    relay: usize,
    device: usize,
    what: What,
}

enum What {
    Connected,
    Text(String),
    Ended(&'static str),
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

    /// Starts a new device of this account and connects it. Anna, Ben, Carl and Dora
    /// have each other as contacts, and nothing else.
    pub fn device(&mut self, name: &str) -> usize {
        let friends = ["anna", "ben", "carl", "dora"].into_iter();
        let friends: Vec<String> = friends.filter(|f| *f != name).map(id).collect();
        self.device_that_knows(keys(name), &friends)
    }

    pub fn device_that_knows(&mut self, keys: Keys, contacts: &[String]) -> usize {
        let device = self.devices.len();
        let file = self.folder.path().join(format!("{device}.sqlite"));
        let mut running = self.run(keys, file);
        let contact = |id: &String| {
            let entry = json!({"id": id, "updatedAt": 1, "data": {"pubkey": id, "addedAt": 1}});
            let values = [(&**id).into(), (&*entry.to_string()).into()];
            Statement::new("INSERT INTO contact (id, entry) VALUES (?1, ?2)", values)
        };
        let contacts: Vec<Statement> = contacts.iter().map(contact).collect();
        running.database.run(&contacts).unwrap();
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
            networks: Vec::new(),
            notes: Vec::new(),
            people: Vec::new(),
            screen: BTreeMap::new(),
            rows: BTreeMap::new(),
            clock_off: 0,
            most_changes: 0,
        }
    }

    fn start(&mut self, device: usize) {
        self.give(device, Input::Start);
        // They connect one after the other.
        if self.relays.len() > 1 {
            self.wait(333 * (self.relays.len() as u64 - 1));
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

    pub fn relay_goes_away(&mut self, relay: usize) {
        self.relays[relay].away = true;
        self.mail.retain(|_, mail| mail.relay != relay);
        let url = self.relays[relay].url.clone();
        for device in std::mem::take(&mut self.relays[relay].connections).into_keys() {
            let (relay, why) = (url.clone(), "it went away");
            self.give(device, Input::Disconnected { relay, why });
        }
    }

    /// The connections with this relay are dead, and nobody is told.
    pub fn cut(&mut self, relay: usize) {
        self.relays[relay].connections.clear();
        self.mail.retain(|_, mail| mail.relay != relay);
    }

    /// And the devices hear that there is a network again, so they do not wait.
    pub fn relay_comes_back(&mut self, relay: usize) {
        self.relays[relay].away = false;
        for device in 0..self.devices.len() {
            self.give(device, Input::Network(true));
        }
    }

    /// The relay ends the live feeds and nothing else.
    pub fn end_feeds(&mut self, relay: usize) {
        let mut devices = Vec::new();
        for (device, connection) in &mut self.relays[relay].connections {
            if connection.asked.remove("inbox").is_some() {
                devices.push(*device);
            }
        }
        for device in devices {
            let text = json!(["CLOSED", "inbox", "error: too busy"]).to_string();
            self.post(relay, device, What::Text(text));
        }
    }

    /// From now on it wants to know who is connected.
    pub fn asks_for_sign_in(&mut self, relay: usize) {
        self.relays[relay].asks_sign_in = true;
        let devices: Vec<usize> = self.relays[relay].connections.keys().copied().collect();
        for device in devices {
            let text = json!(["AUTH", "prove it"]).to_string();
            self.post(relay, device, What::Text(text));
        }
    }

    fn connect(&mut self, relay: usize, device: usize) {
        let now = self.now;
        let it = &mut self.relays[relay];
        assert!(!it.connections.contains_key(&device), "a second connection");
        it.attempts.push((now, device));
        let (asks, hangs_up) = (it.asks_sign_in, it.hangs_up);
        if it.dark {
            return;
        }
        if it.away {
            return self.post(relay, device, What::Ended("it is away"));
        }
        it.connections.insert(device, Connection::default());
        self.post(relay, device, What::Connected);
        if asks {
            let text = json!(["AUTH", "prove it"]).to_string();
            self.post(relay, device, What::Text(text));
        }
        if hangs_up {
            self.relays[relay].connections.remove(&device);
            self.post(relay, device, What::Ended("it hung up"));
        }
    }

    pub fn is_connected(&self, device: usize, relay: usize) -> bool {
        self.relays[relay].connections.contains_key(&device)
    }

    /// What the search box said since this was last asked.
    pub fn networks(&mut self, device: usize) -> Vec<Network> {
        std::mem::take(&mut self.devices[device].networks)
    }

    /// The lines of the log since this was last asked.
    pub fn notes(&mut self, device: usize) -> Vec<String> {
        std::mem::take(&mut self.devices[device].notes)
    }

    /// Someone hands an event to a relay.
    pub fn publish(&mut self, relay: usize, event: Event) {
        self.relays[relay].events.push(event.clone());
        for (device, text) in self.relays[relay].live(&event) {
            self.post(relay, device, What::Text(text.to_string()));
        }
    }

    /// Every device sleeps for so long.
    pub fn sleep(&mut self, ms: u64) {
        self.now += ms;
    }

    /// The devices' clocks, all together.
    pub fn set_clock_back(&mut self, ms: u64) {
        for device in 0..self.devices.len() {
            self.devices[device].clock_off -= ms as i64;
            self.give(device, Input::Wake);
        }
    }

    /// Delivers everything the relay has once more, in the same envelopes.
    pub fn replay(&mut self, relay: usize) {
        let events = self.relays[relay].events.clone();
        for event in &events {
            for (device, text) in self.relays[relay].live(event) {
                self.post(relay, device, What::Text(text.to_string()));
            }
        }
    }

    fn post(&mut self, relay: usize, device: usize, what: What) {
        self.count += 1;
        let it = &self.relays[relay];
        if it.dark {
            return;
        }
        let mut at = self.now;
        if let What::Text(_) = what {
            at += it.delay_ms;
        }
        if let What::Connected = what {
            at += it.slow_connect_ms;
        }
        if matches!(&what, What::Text(text) if text.starts_with("[\"OK\"")) {
            at += it.slow_yes_ms;
        }
        let mail = Mail {
            relay,
            device,
            what,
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

    /// Makes `name` a contact, with this name.
    pub fn knows(&mut self, device: usize, name: &str, role: Option<Role>) {
        let command = Command::AddContact {
            address: id(name),
            name: name.into(),
            role,
            muted: false,
        };
        self.command(device, command);
        self.settle();
    }

    /// Makes a group with these people and returns its id.
    pub fn group(&mut self, device: usize, name: &str, members: &[&str]) -> String {
        self.changes(device);
        let command = Command::NewGroup {
            name: name.into(),
            members: members.iter().map(|name| id(name)).collect(),
        };
        self.command(device, command);
        self.settle();
        self.added(device)
    }

    /// The chat that the device said to go to.
    pub fn added(&mut self, device: usize) -> String {
        let changes = self.changes(device);
        let mut added = changes.iter().filter_map(|change| match change {
            Change::Added { chat } => Some(chat.clone()),
            _ => None,
        });
        let chat = added.next();
        assert!(added.next().is_none(), "only one was added");
        chat.unwrap_or_else(|| panic!("nothing was added: {changes:?}"))
    }

    /// In a group, or anywhere by the id of the chat.
    pub fn write(&mut self, device: usize, chat: &str, text: &str) {
        let command = Command::Send {
            chat: chat.into(),
            text: text.into(),
            reply_to: None,
        };
        self.command(device, command);
    }

    /// The texts that the store of this device has for a chat, oldest first.
    pub fn stored(&mut self, device: usize, chat: &str) -> Vec<String> {
        let texts = "SELECT text FROM message WHERE chat = ?1 ORDER BY written_at, id";
        let rows = self.sql(device, texts, &[chat]);
        rows.iter()
            .map(|row| row.text(0).unwrap().to_owned())
            .collect()
    }

    /// Every table with what is in it, as text.
    pub fn tables(&mut self, device: usize) -> Vec<(String, String)> {
        let tables = "SELECT name FROM sqlite_schema WHERE type = 'table'";
        let names = self.sql(device, tables, &[]);
        let names = names.iter().map(|row| row.text(0).unwrap().to_owned());
        let names: Vec<String> = names.collect();
        let mut all = Vec::new();
        for name in names {
            let select = format!("SELECT * FROM \"{name}\"");
            let rows = self.sql(device, select.leak(), &[]);
            all.push((name, format!("{rows:?}")));
        }
        all
    }

    /// The tables that have this text anywhere.
    pub fn tables_with(&mut self, device: usize, text: &str) -> Vec<String> {
        let mut tables = self.tables(device);
        tables.retain(|(_, rows)| rows.contains(text));
        tables.into_iter().map(|(name, _)| name).collect()
    }

    /// Everyone this device can name.
    pub fn people(&self, device: usize) -> &[Person] {
        &self.devices[device].people
    }

    /// What a command did not do, and why.
    pub fn failures(&mut self, device: usize) -> Vec<String> {
        let changes = self.changes(device).into_iter();
        let failed = |change| match change {
            Change::Failed(why) => Some(why),
            _ => None,
        };
        changes.filter_map(failed).collect()
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    /// The first relay gets this event from somewhere else.
    pub fn deliver(&mut self, event: Event) {
        for (device, text) in self.relays[0].live(&event) {
            self.post(0, device, What::Text(text.to_string()));
        }
        self.relays[0].events.push(event);
    }

    /// Whether the store has something to do.
    pub fn is_storing(&self, device: usize) -> bool {
        !self.devices[device].queue.0.is_empty()
    }

    /// The next batch the store has to do.
    pub fn to_store(&self, device: usize) -> &[Statement] {
        let next = self.devices[device].queue.0.front();
        next.map_or(&[], |(_, batch)| batch)
    }

    /// The store works off one batch.
    pub fn step_store(&mut self, device: usize) {
        let running = &mut self.devices[device];
        let (ticket, batch) = running.queue.0.pop_front().unwrap();
        let answer = running.database.run(&batch);
        self.give(device, Input::Stored { ticket, answer });
    }

    /// The store does not do the next batch.
    pub fn fail_store(&mut self, device: usize) {
        let (ticket, _) = self.devices[device].queue.0.pop_front().unwrap();
        let answer = Err(StoreError("the disk is full".into()));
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
        self.chat(device, &id(chat))
    }

    /// The same by the id of a chat, for a group.
    pub fn chat(&self, device: usize, chat: &str) -> Option<&Chat> {
        self.devices[device].rows.get(chat)
    }

    /// The chats in the list, from top to bottom.
    pub fn list(&self, device: usize) -> Vec<&str> {
        let mut rows: Vec<&Chat> = self.devices[device].rows.values().collect();
        rows.sort_by_key(|row| std::cmp::Reverse((row.is_pinned, row.at)));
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
            match change {
                Change::Log(line) => running.notes.push(line),
                Change::Network(network) => running.networks.push(network),
                Change::People(people) => running.people = people,
                change => {
                    running.show(&change);
                    running.changes.push(change);
                }
            }
        }
        for (url, call) in wire.0 {
            let relay = self.relays.iter().position(|r| r.url == url).unwrap();
            let text = match call {
                Call::Open => {
                    self.connect(relay, device);
                    continue;
                }
                Call::Close => {
                    self.relays[relay].connections.remove(&device);
                    let gone = |mail: &Mail| (mail.relay, mail.device) == (relay, device);
                    self.mail.retain(|_, mail| !gone(mail));
                    continue;
                }
                Call::Send(text) => text,
            };
            self.log
                .push(format!("{} {device} > {url} {text}", self.now));
            if self.is_connected(device, relay) && !self.relays[relay].dark {
                for (to, text) in self.relays[relay].hear(device, &text) {
                    self.post(relay, to, What::Text(text));
                }
            }
        }
    }

    /// Lets everything happen that happens without time passing.
    pub fn settle(&mut self) {
        for _ in 0..30_000 {
            if !self.step() {
                return;
            }
        }
        panic!("this never comes to rest: somebody goes on answering");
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
                what,
            } = entry.remove();
            let relay = self.relays[relay].url.clone();
            let input = match what {
                What::Connected => Input::Connected { relay },
                What::Ended(why) => Input::Disconnected { relay, why },
                What::Text(text) => {
                    self.log
                        .push(format!("{} {device} < {relay} {text}", self.now));
                    Input::Heard { relay, text }
                }
            };
            self.give(device, input);
            return true;
        }
        let due = |device: &Running| device.next_wake().is_some_and(|at| at <= self.now);
        if let Some(device) = self.devices.iter().position(due) {
            self.give(device, Input::Wake);
            return true;
        }
        false
    }

    /// Lets the next thing happen after so much time, and first what was due by then.
    pub fn slow_step(&mut self, ms: u64) {
        self.now += ms;
        for device in 0..self.devices.len() {
            let wake = self.devices[device].core.next_wake();
            if wake.is_some_and(|at| at <= self.now) {
                self.give(device, Input::Wake);
            }
        }
        self.step();
    }

    /// Waits until the log of what goes to and from the relays has a new line with all
    /// of these texts, and no moment longer.
    pub fn wait_for(&mut self, texts: &[&str]) {
        let before = self.log.len();
        let new = |line: &String| texts.iter().all(|text| line.contains(text));
        for _ in 0..100_000 {
            if self.log[before..].iter().any(new) {
                return;
            }
            if !self.step() {
                self.now += 1;
            }
        }
        panic!("nobody said {texts:?}");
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
            Change::Deleted { ids } => {
                return self.screen.retain(|place, _| !ids.contains(&place.id));
            }
            Change::Gone { chat, .. } => {
                self.rows.remove(chat);
                return self.screen.retain(|_, message| message.chat != *chat);
            }
            _ => return,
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
