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
made per wake-up, so that a key press gets its turn. What waits for a relay is saved without its
envelope, and gets a new one at every attempt (MSG-021).

## How a part plugs in

- **Messages** (2): `src/messages.rs`. A new thing to do is a `Command`, something to show is a `Change`,
  a store answer is a variant of `messages::After`.
- **Connections** (3): `src/relays.rs`, and the sockets and keychain in `../chat-native`. For now the
  platform opens connections and reports them. When the core decides when to connect (REL-010 to
  REL-028), `Sockets` gets that call.
- **Contacts, groups, tasks, deletes** (4) and **own devices** (5): a file each, with its own `After`. To send
  something, save a `Packet` after its message in the same batch, then hand it to `Relays::add`. It is saved only if
  the message is there, so something that is no message needs a condition of its own.
- **A write that failed.** What a relay told us is written with `Core::keep`, which repeats a failed write by itself, with
  growing waits: the relay may never say it again. What a person asked for is not repeated; the screen says that it failed.
- Tests: `tests/rules/`, one file per part. `world.rs` has the relays, the clock and the devices.

## What is stored

One SQLite file per account: `schema/1.sql`. Contacts and groups keep their sync entry as it is on the
relay, so a field we do not know survives, and a deleted one stays as a deleted entry.

| Table | For |
|---|---|
| `account` | whose file it is (SYN-048), this device's place in the catalog (SYN-047) |
| `contact` | CNT-006, CNT-074, SYN-001, SYN-016, DEL-020 to DEL-022, DEL-040 to DEL-043 |
| `group_chat` | GRP-004, GRP-025, GRP-040, GRP-084, DEL-060 to DEL-065, SYN-014, SYN-015 |
| `chat` | DEL-008, DEL-009, SYN-001, SYN-002, LST-032, LST-043 |
| `message` | MSG-002, MSG-004, MSG-031, MSG-060 to MSG-062, MSG-070, MSG-071, MSG-080, MSG-100, MSG-101, FIL-015, SRC-005 |
| `deleted` | DEL-001 to DEL-005, DEL-010, DEL-029, DEL-041, DEL-080, DEL-082 |
| `read_position` | MSG-081, MSG-084, MSG-086, SYN-020. `chat` is the chat's own id, as in `chat.id` and `message.chat`; part 5 converts the keys of the read-state record where it reads and writes it |
| `catalog` | SYN-010 to SYN-012, SYN-050, SYN-052, LST-001, LST-010 |
| `outgoing` | MSG-020, MSG-021, GRP-019, DEL-044 |
| `handled` | MSG-041 to MSG-043, SYN-030 |

A chat has no column for direct, group or task. The id and the group's entry say so, and then a task
cannot stand in the wrong place (GRP-025).

To change the schema, add `2.sql` and name it in `src/store.rs`. Until the first release, change `1.sql`.
