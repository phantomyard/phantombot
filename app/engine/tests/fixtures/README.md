# Recorded test data

## phantomchat-recorded.json

What today's PhantomChat app puts on the wire, recorded on 2026-12-31 from version 1.0.603.
The engine's tests read all of it (`src/channels/phantomchat/recorded_tests.rs`), and so must
the new app (#1283): whatever it sends or stores has to stay readable for the old one, and the
other way round.

**How it was made.** Two throwaway accounts, Alex and Nova, used the app in a browser; a third,
Mira, was only added to a group. An in-memory relay and file server took the place of the real
ones, so none of these events left the computer. An independent decoder (nostr-tools and Node)
wrote down what is inside each event; the Rust tests compare with that. The file holds data only, no code of the app.

**Each entry of `events`** has a name, one line that says what it is, who sent it, who can read
it (`reader`), the `event` as it was sent, and what is inside: `message` for a wrapped message,
`content` for a sync record or a connection signal. `files` holds the uploaded files by their
address, with the permission the app sent along. `relaySignIn` is the answer to a relay that
asks who you are. Everything inside a 1059 is a kind 14, files too: the app never sends kind 15.

**The voice note is not a real recording.** The browser ran without a screen on a server and used
Chromium's built-in fake microphone (`--use-fake-device-for-media-stream`), which plays one short
beep every half second. No person or room was recorded. The pictures are 4 by 4 pixels and the text file is one
made-up sentence.

**The accounts are published test phrases.** Everyone knows their keys. Never use them for a
real person.

**Left out on purpose**

| What | Why |
|---|---|
| Activity bubble (20002), offer of a direct connection (30078, `phantomchat-p2p`) | Only phantoms send these; the engine's own tests cover them |
| Real connection offers and addresses | They would show the network address of the computer that recorded them. The recorded signals have made-up contents |
| Presence (30315), HTTP sign-in (27235) | Today's app sends neither: presence is a question and an answer inside 1059, and push is switched off |
| Folders someone made, groups made before October | Not recorded yet. Record them before the part that reads them is built |
| Local tools and group requests | Need the desktop app or a phantom on the other side; their formats have their own tests |

## phantomchat-ts.json

Recorded earlier from the TypeScript engine, with made-up keys.
