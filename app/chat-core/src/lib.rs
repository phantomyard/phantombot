//! The rules of the new chat app (#1283), without a screen, socket, file,
//! thread or clock. `README.md` says how it runs and how a new part plugs in.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nostr::secp256k1::rand::{CryptoRng, RngCore};
use nostr::Keys;
use phantomyard_chat_protocol::crypto::{Rumor, V2Context};

mod messages;
mod reactions;
mod receiving;
pub mod records;
mod relays;
mod search;
mod sending;
pub mod store;
mod unread;

pub use messages::{Chat, Message, Page, Place, Quote, Reaction, State};
use relays::{Packet, Relays};
pub use search::{Kind, Search};
use sending::Act;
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
        /// The id of the message it answers.
        reply_to: Option<String>,
    },
    /// "Try again" on a message that has failed.
    Retry {
        id: String,
    },
    /// Changes an own text.
    Edit {
        id: String,
        text: String,
    },
    /// Puts a reaction on a message, or takes the own one off.
    React {
        id: String,
        emoji: String,
        on: bool,
    },
    /// This chat is on screen now, and no other. Gives its newest messages.
    Open {
        chat: String,
    },
    /// No chat can be seen: back in the list, or the app is hidden.
    Leave,
    MarkRead {
        chat: String,
    },
    History {
        chat: String,
        page: Page,
    },
    Search(Search),
    /// "Show when I read, work and am online" (REL-075), so far for "read".
    ShowActivity(bool),
}

/// What a screen has to show. Never holds a secret.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The whole list, as this device knows it, the newest on top.
    Chats(Vec<Chat>),
    /// A new row, or what has become of one. Its place follows from its last message.
    Chat(Chat),
    /// Everything in this chat is read: its number goes.
    Read { chat: String },
    /// An own message, or any message in the open chat: new, or what has become of
    /// one that is on screen.
    Message(Message),
    /// This message was not saved: take it away and say so.
    NotSent { id: String },
    /// Oldest first.
    History {
        chat: String,
        messages: Vec<Message>,
        /// The times of the oldest and the newest message that is stored.
        span: Option<(i64, i64)>,
        /// The message to go to, for [`Page::Around`].
        at: Option<String>,
    },
    /// The answer to the last search only: how many there are, and the next of them,
    /// newest first.
    Found { count: i64, messages: Vec<Message> },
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
    /// What it is about. There is one write at a time with a name, and of two that
    /// wait the later one stays, because it has all that the earlier one had:
    /// - an envelope: `in_hand` lets no second one come this far;
    /// - `<id> <reader>` and `<id> failed`: the same statements every time;
    /// - `read <chat>`: made from all that is unread in the store, and an earlier
    ///   write that is not done left its messages unread there.
    name: String,
    /// Ends as [`Core::show`] wants it, if there is something to show or send.
    batch: Vec<Statement>,
    /// To send, if the batch saved them.
    packets: Vec<Packet>,
    /// A message that a relay has now. The other device did not confirm it yet if
    /// the first statement returned a row.
    unconfirmed: Option<Packet>,
    attempts: u32,
    next_at: u64,
}

impl Write {
    fn new(name: String, batch: Vec<Statement>) -> Self {
        Self {
            name,
            batch,
            packets: Vec::new(),
            unconfirmed: None,
            attempts: 0,
            next_at: 0,
        }
    }
}

pub struct Core {
    keys: Keys,
    relays: Relays,
    /// Opens the envelopes of today's app.
    v2: V2Context,
    /// The contacts, and what each is.
    people: BTreeMap<String, String>,
    /// The chat on screen.
    open: Option<String>,
    /// Whether read receipts may go out.
    shows_activity: bool,
    /// When the last own message was written: the next one is later.
    last_written: u64,
    /// The envelopes that are being handled, by id.
    in_hand: BTreeSet<String>,
    /// Opened envelopes for chats that are not on screen. They have time.
    later: VecDeque<(String, Rumor)>,
    /// How many searches there were.
    searches: u64,
    waiting: BTreeMap<u64, After>,
    /// The names of the writes the store has now, each with the one to do next.
    writing: BTreeMap<String, Option<Write>>,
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
            v2: V2Context::new(keys.clone()),
            keys,
            people: BTreeMap::new(),
            open: None,
            shows_activity: true,
            last_written: 0,
            in_hand: BTreeSet::new(),
            later: VecDeque::new(),
            searches: 0,
            waiting: BTreeMap::new(),
            writing: BTreeMap::new(),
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
            Input::Command(command) => self.command(command, out),
            Input::Connected { relay } => self.relays.connected(&relay, out),
            Input::Disconnected { relay } => self.relays.disconnected(&relay),
            Input::Heard { relay, text } => {
                let heard = self.relays.heard(&relay, &text, out);
                for packet in heard.confirmed {
                    self.confirmed(packet, out);
                }
                if let Some(event) = heard.event {
                    self.envelope(event, out);
                }
            }
            Input::Wake => {
                self.write_again(out);
                for packet in self.relays.wake(&self.keys, out) {
                    self.gave_up(&packet, out);
                }
                let some = self.later.len().min(relays::AT_ONCE);
                for (envelope, rumor) in self.later.drain(..some).collect::<Vec<_>>() {
                    self.take_in(envelope, rumor, out);
                }
            }
        }
        std::mem::take(&mut self.changes)
    }

    fn command(&mut self, command: Command, out: &mut Outside) {
        match command {
            Command::Send {
                chat,
                text,
                reply_to,
            } => self.send(chat, text, reply_to, out),
            Command::Retry { id } => self.retry(id, out),
            Command::Edit { id, text } => self.act(id, Act::Edit(text), out),
            Command::React { id, emoji, on } => self.act(id, Act::React { emoji, on }, out),
            Command::Open { chat } => {
                self.open = Some(chat.clone());
                self.history(chat.clone(), None, out);
                self.read_chat(chat, false, out);
            }
            Command::Leave => self.open = None,
            Command::MarkRead { chat } => self.read_chat(chat, true, out),
            Command::History { chat, page } => self.history(chat, Some(page), out),
            Command::Search(search) => self.search(search, out),
            Command::ShowActivity(on) => self.show_activity(on, out),
        }
    }

    /// When to call with [`Input::Wake`]. Ask again after every input. A time that
    /// has passed means "as soon as nothing else is waiting".
    pub fn next_wake(&self) -> Option<u64> {
        let writes = self.failed.values().map(|write| write.next_at);
        let later = self.later.front().map(|_| 0);
        writes.chain(self.relays.next_wake()).chain(later).min()
    }

    fn submit(&mut self, batch: Vec<Statement>, after: After, out: &mut Outside) {
        self.tickets += 1;
        self.waiting.insert(self.tickets, after);
        out.store.submit(self.tickets, batch);
    }

    /// Submits a write that must not get lost when the store fails. While another
    /// with its name is not done, it waits for that one, and no longer than that one.
    fn keep(&mut self, mut write: Write, out: &mut Outside) {
        if let Some(failed) = self.failed.get_mut(&write.name) {
            (write.attempts, write.next_at) = (failed.attempts, failed.next_at);
            *failed = write;
        } else if let Some(next) = self.writing.get_mut(&write.name) {
            *next = Some(write);
        } else {
            self.writing.insert(write.name.clone(), None);
            self.submit(write.batch.clone(), After::Kept(write), out);
        }
    }

    fn written(&mut self, write: Write, answer: Answer, out: &mut Outside) {
        let now = out.clock.now_ms();
        let next = self.writing.remove(&write.name).flatten();
        match answer {
            Ok(rows) => {
                self.in_hand.remove(&write.name);
                let did = self.show(&rows, write.packets, out);
                if let Some(packet) = write.unconfirmed.filter(|_| did) {
                    self.repeat(&packet, now);
                }
                if let Some(next) = next {
                    self.keep(next, out);
                }
            }
            Err(_) => {
                let failed = Write {
                    next_at: now + relays::wait_ms(write.attempts),
                    attempts: write.attempts + 1,
                    ..next.unwrap_or(write)
                };
                self.failed.insert(failed.name.clone(), failed);
            }
        }
    }

    fn write_again(&mut self, out: &mut Outside) {
        let now = out.clock.now_ms();
        let due = self.failed.values().filter(|write| write.next_at <= now);
        let names = due.take(relays::AT_ONCE).map(|write| write.name.clone());
        for name in names.collect::<Vec<_>>() {
            if let Some(write) = self.failed.remove(&name) {
                self.keep(write, out);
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
            relays::without_receipts(),
            // The app stopped while a secret was on its way, and nobody has it now.
            Statement::new(
                "UPDATE message SET state = -1 WHERE state = 0
                     AND NOT EXISTS (SELECT 1 FROM outgoing WHERE outgoing.id = message.id)",
                [],
            ),
            messages::chats(),
            relays::outgoing(),
            receiving::people(),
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
        self.shows_activity = rows[1][0].integer(1) != Ok(0);
        self.changes.push(messages::chat_list(&rows[4]));
        self.relays.read(&rows[5]);
        self.read_people(&rows[6]);
        for input in std::mem::take(&mut self.early) {
            self.changes = self.handle(input, out);
        }
    }
}
