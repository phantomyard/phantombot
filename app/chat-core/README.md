# The chat core

Everything the new chat app (#1283) decides, in one library for desktop, phone and browser: what to
store, send and show. The rules it follows are in `../behaviour/`.

## How it runs

`Core::handle` takes in one thing that happened and returns what to show for it. It never waits and
starts nothing by itself.

| In (`Input`) | Out |
|---|---|
| a command from a screen | changes for the screen: the return value |
| a relay connected, said something or went away | texts for a relay: `Sockets::send` |
| the store answered a batch | batches for the store: `Store::submit` |
| the time of `next_wake` has come | the next time to wake up: `next_wake` |

The platform owns the loop: hand in what happens, show the changes, sleep until `next_wake`. Time and
random numbers come from `Clock` and `Random`. The account key is a value given to `Core::new`, not a
trait: the keychain is asked once, before there is a core, and dropping the core forgets the key.

**Why this and not async code or a thread.** Everything runs in the order it came in, so a test needs
no real time and always gives the same result. A browser worker, where storage answers later, looks the
same as a computer. A stuck disk cannot hold up your own message, because nothing in here can wait for
it. The price: code that needs an answer from the store goes on in another function, named by a variant
of `After`.

**The store runs SQL that the core wrote.** A batch is done as a whole or not at all, in the order it was
submitted. So a crash never leaves half of something, and "was it deleted?" and "save it" are one step.
A platform only has to run statements; the queries exist once.

**Nothing big at once.** Messages stay in the store and are read by the page. At most 10 envelopes are
made, and 10 received ones stored, per wake-up, so that a key press gets its turn; the chat on screen goes first. What waits for a relay is saved without its
envelope, and gets a new one at every attempt (MSG-021).

## How a part plugs in

- **Messages** (2): `src/messages.rs` has the form, the storing and the reading of a message; sending, receiving,
  unread, reactions and search have a file each. A new thing to do is a `Command`, something to show is a `Change`,
  a store answer is a variant of `After`.
- **Connections** (3): `src/relays.rs`, and the sockets and keychain in `../chat-native`. For now the
  platform opens connections and reports them. When the core decides when to connect (REL-010 to
  REL-028), `Sockets` gets that call.
- **Contacts, groups, tasks, deletes** (4) and **own devices** (5): a file each, with its own `After`.
  - Who may write is decided in `Core::is_admitted`, and only there (MSG-046).
  - After every change to the contacts, run `receiving::people()` and hand the rows to `Core::read_people`: today's app writes
    in envelopes that open only with the sender's key, and what a contact is decides what `/secret` does.
  - A group message or control message is left alone and not marked as handled, so part 4 gets the ones that came before it.
  - Deleting is one row in `deleted`, plus removing the message itself. Triggers clear ticks, edits, reactions and what
    still waits in `outgoing`. `Relays` has a copy of what waits, so a delete must take it out there too, with `Relays::withdraw`:
    after that no relay gets it again, also not after a late sign-in.
  - The time of a delete comes from `Core::next_time`. Then a text that is typed right after it is later, and is not refused.
  - Part 5 fills `read_position.elsewhere`. New messages up to that position are not unread.
- **To write and send in one step**: a batch whose first statement returns a row if it did anything, then a
  `Packet::save` for each packet, then `views`. `Core::show` reads the answer: it sends what was saved and tells
  the screen. A packet is saved only if the message it is about is there.
- **The store answers later.** What was true at the press may be over by then. So a condition stands in the batch itself, or
  is looked at again when the answer comes: is the chat still on screen, is the switch still on, is it still the same connection.
- **A write that failed.** What a relay told us is written with `Core::keep`, which repeats a failed write by itself, with
  growing waits: the relay may never say it again. What a person asked for is not repeated; the screen says that it failed.
- **Two writes with one name** never run at once. The later one takes the place of one that waits, and keeps its waiting time.
  So a new kind of name is only right if the later write has everything the earlier one had; `Write::name` says why for each.
- Tests: `tests/rules/`, one file per part. `world.rs` has the relays, the clock and the devices.

## Known limits

- After a restart, a message that a relay took is not sent again when the other device never confirmed it (MSG-022).

## Search

It reads every text with `LIKE`. SQLite's full text index (FTS5, trigram) was tried with 100,000 messages: it cannot find
a word of two characters, which most Chinese words are, it took 14 seconds to build and made the file three times
as large. Reading everything takes 0.04 to 0.1 seconds. SQLite knows small and capital letters only for A to Z, so
`message.folded` has the text in small letters where that matters.

## What is stored

One SQLite file per account: `schema/1.sql`. Contacts and groups keep their sync entry as it is on the
relay, so a field we do not know survives, and a deleted one stays as a deleted entry.

| Table | For |
|---|---|
| `account` | whose file it is (SYN-048), this device's place in the catalog (SYN-047), the switch of REL-075 |
| `contact` | CNT-006, CNT-074, SYN-001, SYN-016, DEL-020 to DEL-022, DEL-040 to DEL-043 |
| `group_chat` | GRP-004, GRP-025, GRP-040, GRP-084, DEL-060 to DEL-065, SYN-014, SYN-015 |
| `chat` | DEL-008, DEL-009, SYN-001, SYN-002, LST-032, LST-043 |
| `message` | MSG-002, MSG-004, MSG-031, MSG-060 to MSG-062, MSG-070, MSG-071, MSG-080, MSG-100, MSG-101, FIL-015, SRC-003 to SRC-005 |
| `early` | ticks and edits that came before their message: MSG-030, MSG-034, MSG-100 |
| `reaction` | CMP-040 to CMP-046 |
| `deleted` | DEL-001 to DEL-005, DEL-010, DEL-029, DEL-041, DEL-080, DEL-082 |
| `read_position` | MSG-081, MSG-084, MSG-086, SYN-020. `chat` is the chat's own id, as in `chat.id` and `message.chat`; part 5 converts the keys of the read-state record where it reads and writes it |
| `catalog` | SYN-010 to SYN-012, SYN-050, SYN-052, LST-001, LST-010 |
| `outgoing` | MSG-020, MSG-021, GRP-019, DEL-044 |
| `handled` | MSG-041 to MSG-043, SYN-030 |

A chat has no column for direct, group or task. The id and the group's entry say so, and then a task
cannot stand in the wrong place (GRP-025).

To change the schema, add `2.sql` and name it in `src/store.rs`. Until the first release, change `1.sql`.
