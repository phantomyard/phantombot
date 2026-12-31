//! The rules of the new chat app (#1283), without a screen, socket, file,
//! thread or clock. `README.md` says how it runs and how a new part plugs in.
use std::collections::{BTreeMap, BTreeSet};

use nostr::secp256k1::rand::{CryptoRng, RngCore};
use nostr::Keys;

mod messages;
pub mod records;
mod relays;
pub mod store;

pub use messages::{Chat, Message, Place, State};
use relays::Relays;
use store::{Answer, Statement, StoreError};

/// The database. It works off the batches in the order they came, each as a
/// whole or not at all, and hands every answer back as [`Input::Stored`].
pub trait Store {
    fn submit(&mut self, ticket: u64, batch: Vec<Statement>);
}

/// The open connections. Sending does not wait; a text for a relay that has just
/// gone away is lost.
pub trait Sockets {
    fn send(&mut self, relay: &str, text: String);
}

pub trait Clock {
    fn now_ms(&self) -> u64;
}

pub trait Random: RngCore + CryptoRng {}
impl<R: RngCore + CryptoRng> Random for R {}

/// Everything the core can reach.
pub struct Outside<'a> {
    pub store: &'a mut dyn Store,
    pub sockets: &'a mut dyn Sockets,
    pub clock: &'a dyn Clock,
    pub random: &'a mut dyn Random,
}

/// Everything that can happen to the core.
pub enum Input {
    /// The first one, and again when the person presses "try again".
    Start,
    Command(Command),
    Connected {
        relay: String,
    },
    Heard {
        relay: String,
        text: String,
    },
    Disconnected {
        relay: String,
    },
    Stored {
        ticket: u64,
        answer: Answer,
    },
    /// The time of [`Core::next_wake`] has come.
    Wake,
}

/// What a screen can ask.
pub enum Command {
    Send {
        chat: String,
        text: String,
    },
    /// The newest messages of a chat, or the ones before a place in it.
    History {
        chat: String,
        before: Option<Place>,
    },
}

/// What a screen has to show. Never holds a secret.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The whole list, once, as this device knows it.
    Chats(Vec<Chat>),
    /// A new message, or a new state of one that is already on screen.
    Message(Message),
    /// An own message that is on screen got further.
    State { id: String, state: State },
    /// This message was not saved: take it away and say so.
    NotSent { id: String },
    /// Oldest first.
    History {
        chat: String,
        messages: Vec<Message>,
    },
    /// Something the person asked for did not work.
    Failed(String),
}

/// What to do when the store has answered.
enum After {
    Start,
    Message(messages::After),
    Kept(Write),
}

/// A write of something that nobody will tell us again. It is repeated until the
/// store has done it.
struct Write {
    /// What it is about. The name says it all: the same name is the same write, so
    /// while there is one, another is dropped.
    name: String,
    batch: Vec<Statement>,
    /// To show when it is done, if the first statement returned a row.
    change: Change,
    attempts: u32,
    next_at: u64,
}

pub struct Core {
    keys: Keys,
    relays: Relays,
    /// When the last own message was written: the next one is later.
    last_written: u64,
    waiting: BTreeMap<u64, After>,
    /// The names of all writes that are not done, waiting or in flight, and of the
    /// envelopes that are being looked up.
    busy: BTreeSet<String>,
    /// Writes that failed, by name.
    failed: BTreeMap<String, Write>,
    tickets: u64,
    started: bool,
    /// What came in before the store was read.
    early: Vec<Input>,
    changes: Vec<Change>,
}

impl Core {
    /// `keys` come from the keychain. Dropping the core forgets them.
    /// `None` when an address is not that of a relay.
    pub fn new(keys: Keys, relays: &[&str]) -> Option<Self> {
        Some(Self {
            relays: Relays::new(&keys, relays)?,
            keys,
            last_written: 0,
            waiting: BTreeMap::new(),
            busy: BTreeSet::new(),
            failed: BTreeMap::new(),
            tickets: 0,
            started: false,
            early: Vec::new(),
            changes: Vec::new(),
        })
    }

    /// Takes in one thing that happened and returns what to show for it. Never
    /// waits, and does a small piece of work at most.
    pub fn handle(&mut self, input: Input, out: &mut Outside) -> Vec<Change> {
        match input {
            Input::Start => self.start(out),
            Input::Stored { ticket, answer } => match self.waiting.remove(&ticket) {
                Some(After::Start) => self.read(answer, out),
                Some(After::Message(after)) => self.message_stored(after, answer, out),
                Some(After::Kept(write)) => self.written(write, answer, out),
                None => {}
            },
            input if !self.started => self.early.push(input),
            Input::Command(Command::Send { chat, text }) => self.send(chat, text, out),
            Input::Command(Command::History { chat, before }) => self.history(chat, before, out),
            Input::Connected { relay } => self.relays.connected(&relay, out),
            Input::Disconnected { relay } => self.relays.disconnected(&relay),
            Input::Heard { relay, text } => {
                let heard = self.relays.heard(&relay, &text, out);
                for packet in heard.confirmed {
                    self.confirmed(&packet, out);
                }
                if let Some(event) = heard.event {
                    self.envelope(event, out);
                }
            }
            Input::Wake => {
                self.write_again(out);
                self.relays.wake(&self.keys, out);
            }
        }
        std::mem::take(&mut self.changes)
    }

    /// When to call with [`Input::Wake`]. Ask again after every input. A time that
    /// has passed means "as soon as nothing else is waiting".
    pub fn next_wake(&self) -> Option<u64> {
        let writes = self.failed.values().map(|write| write.next_at);
        writes.chain(self.relays.next_wake()).min()
    }

    fn submit(&mut self, batch: Vec<Statement>, after: After, out: &mut Outside) {
        self.tickets += 1;
        self.waiting.insert(self.tickets, after);
        out.store.submit(self.tickets, batch);
    }

    /// Submits a batch that must not get lost when the store fails.
    fn keep(&mut self, name: String, batch: Vec<Statement>, change: Change, out: &mut Outside) {
        if !self.busy.insert(name.clone()) {
            return;
        }
        let write = Write {
            name,
            batch: batch.clone(),
            change,
            attempts: 0,
            next_at: 0,
        };
        self.submit(batch, After::Kept(write), out);
    }

    fn written(&mut self, mut write: Write, answer: Answer, out: &mut Outside) {
        match answer {
            Ok(rows) => {
                self.busy.remove(&write.name);
                if !rows[0].is_empty() {
                    self.changes.push(write.change);
                }
            }
            Err(_) => {
                write.next_at = out.clock.now_ms() + relays::wait_ms(write.attempts);
                write.attempts += 1;
                self.failed.insert(write.name.clone(), write);
            }
        }
    }

    fn write_again(&mut self, out: &mut Outside) {
        let now = out.clock.now_ms();
        let due = self.failed.values().filter(|write| write.next_at <= now);
        let names = due.take(relays::AT_ONCE).map(|write| write.name.clone());
        for name in names.collect::<Vec<_>>() {
            if let Some(write) = self.failed.remove(&name) {
                self.submit(write.batch.clone(), After::Kept(write), out);
            }
        }
    }

    fn start(&mut self, out: &mut Outside) {
        if self.started {
            return;
        }
        let mut device = [0; 16];
        out.random.fill_bytes(&mut device);
        let batch = vec![
            store::open_account(&self.keys.public_key().to_hex(), device),
            store::account(),
            messages::chats(),
            relays::outgoing(),
        ];
        self.submit(batch, After::Start, out);
    }

    fn read(&mut self, answer: Answer, out: &mut Outside) {
        // Someone was quicker with "try again" than the store.
        if self.started {
            return;
        }
        let answer = answer.and_then(|rows| {
            if rows[1][0].text(0)? == self.keys.public_key().to_hex() {
                Ok(rows)
            } else {
                Err(StoreError("the file is of another account".into()))
            }
        });
        let rows = match answer {
            Ok(rows) => rows,
            Err(error) => return self.changes.push(Change::Failed(error.0)),
        };
        self.started = true;
        self.changes.push(messages::chat_list(&rows[2]));
        self.relays.read(&rows[3]);
        for input in std::mem::take(&mut self.early) {
            self.changes = self.handle(input, out);
        }
    }
}
