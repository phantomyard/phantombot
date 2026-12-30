# Channels — contributor invariants

Part of the phantombot contributor guide: the channel-agnostic core, the Telegram / PhantomChat / ACP adapters, streaming and reply modality. The index of every invariant is in [`/AGENTS.md`](../../../AGENTS.md). Numbers are stable identifiers — code comments and tests cite them — so a new rule takes the next free number and nothing is renumbered or reused (the one-time renumbering into 71–73 and 77 is recorded in AGENTS.md). Only the `### N.` headings below, each with its `inv-N` anchor, are numbered invariants; a numbered list in an intro section is prose, so never cite its item numbers. Each rule records a real incident; a deliberate, documented trade-off is not a defect.

## Channel layer (core + adapters)

The `rust` integration branch builds R5 under
`app/engine/src/channels/phantomchat/`. The protocol module uses `nostr` for
NIP-44/Schnorr and RustCrypto for the existing `pc-v2` and Blossom AES-GCM wire
formats. It performs no identity or config writes. Unit fixtures in
`app/engine/tests/fixtures/phantomchat-ts.json` were recorded from the
TypeScript implementation using synthetic test keys; these are public test
material, never real identities. `cargo run -p phantomyard-engine --example
phantomchat_interop` emits native messages for checks against PhantomChat's own
receiver. Native `channels/routing.rs` mirrors name and explicit-mention
matching, human-thread addressing, sanitized catch-up envelopes, and the per-group
10,000-handoff runaway guard. Handoffs to any teammate consume the same counter;
only a human message resets it, and an addressed over-budget handoff sends one
pause notice. The limit is injectable for tests and shared with prompt fragments.
These helpers neither authenticate a sender nor dispatch a turn: live wiring must
apply membership, bot-identity, own-echo and perimeter gates before admission.
The routing fixtures record TypeScript answers, including Unicode/ASCII boundary
cases and attacker-controlled envelope fields. Native `relay_session.rs` uses
`tokio-tungstenite` with rustls/WebPKI roots and `nostr` NIP-42 signing. A session
has one owner, bounded connection/operation deadlines, frame/subscription/queue
limits, verified filter-matched inbound events, and explicit reconnect replay.
Authentication acknowledgement replays subscriptions and permits one rejected
publish retry; unanswered/rejected authentication is an error, never a detached
rejection. `OK:true` is not proof of storage. Native `relay_pool.rs` provides a bounded
outbound primitive: up to 32 targets and 32 owned publish jobs, parallel ACKs,
first-accept return, then background relay-specific exact-id readback after all
ACKs settle. It uses separate outbound sessions, leaving inbound warm sessions
alone. Storage results feed per-relay health and known recovery ids; two verified
copies satisfy the quorum, and ephemeral events skip storage checks. Callers must
drain completed reports or `flush()` regularly; a full queue refuses more work.
Close/drop cancels owned jobs and never scores cancellation as a relay drop.
Native `relay_reader.rs` owns one persistent read worker per normalized relay,
independent of write quarantine. Workers replay unchanged filters after reconnect,
use capped jittered exponential backoff (a handshake alone never resets it), and
send verified events and EOSE in order through a bounded queue. Backpressure
waits for capacity instead of dropping messages. A refused subscription gets a
bounded authentication/replay grace even when other subscriptions remain active;
idle timeouts preserve the socket, unanswered AUTH reconnects. Failures are
explicit notices, never synthetic EOSE. Downstream must ingest/deduplicate replayed
events and mark catch-up success only after processing the corresponding EOSE.
Close/drop aborts connect, retry sleeps and blocked sends; replacement callers
must close the old reader. Native `relay_catchup.rs` supplies bounded one-shot
pulls over every normalized read relay, gated on live state and a monotonic
15-second cadence. Filters retain kinds 1059/7/5, our recipient tag and a rolling
90-second overlap window. A 32-slot queue and 4,096 unique-event cap bound each
pull; overload is a failure, never a successful truncated history. Its hard
four-second deadline includes ingestion, and its sink must be the same
id/rumor-deduplicating path used by live pushes. Per-poll id deduplication does
not replace that shared sink. Partial relay failures remain explicit; the last
successful poll advances only after all EOSE responses and awaited ingestion
acknowledgements. Cancelling a poll drops its owned sockets and retains retry
cadence. This coordinator opens separate pull sockets and does not start a timer
or wire the channel server. The outbound pool's `offer_recovery_probe` accepts
cadence opportunities from the inbound poll: a single owned job reads one
previously confirmed exact event from one dropping-quarantined relay. Connect,
AUTH and readback share a hard deadline; a miss adds no strikes, and only a
verified match can release quarantine. Probe completion/error reports are bounded
and must be drained separately from publish reports. Close/drop cancels probes;
an aborted or panicked job clears its single-flight latch. The caller still must
dispatch maintenance on fixed-rate poll wakes and drain both queues.
Native `transport.rs` opens the live inbox and shares ingestion between push
and catch-up. The startup gate opens after each distinct read relay sends inbox
EOSE or after eight seconds. Push notices retain their receipt time so queued
history stays history across the fallback.

As of #168 the channel layer is split into a **channel-agnostic core** and **thin per-channel adapters**, so a second transport (Matrix, Slack, …) is a small adapter rather than a fork of the engine.

- **`app/engine/src/channels/`** is channel-blind. `daemon_turn.rs`, `streaming.rs` and `turn_reply.rs` hold the streaming turn loop; `channels/routing.rs` is the pure group-reply decision; `prompts.rs` holds the channel-layer prompt suffixes (`VOICE_REPLY_INSTRUCTION`, the capture nudge, the voice-unavailable message); the contract is `Channel` / `ChannelTransport` / `ChannelMessage`, a `ChannelCapabilities` object (`voice` / `typing` / `attachments` / `encryption`), and `encrypt`/`decrypt` hook signatures.
- **`app/engine/src/channels/telegram_*.rs`** is the first adapter: `telegram_poll.rs` (updates in), `telegram_parse.rs` (update → `ChannelMessage`), `telegram_admission.rs` (who may speak), `telegram_format.rs` and `telegram_turn.rs` (replies out); the HTTP client is `app/engine/src/telegram_api.rs`.

Two invariants worth knowing before you touch this:

1. **IDs are channel-neutral strings.** The core speaks `conversationId: string` / `senderId: string`. Telegram's numeric ids are normalized at the adapter boundary only — `String(chat.id)` on ingest (`channels/telegram_parse.rs`), and `Number(conversationId)` right before the Telegram API call. Don't reintroduce a numeric id into the core contract; Matrix/Slack ids aren't numbers. The numeric update-notify recipient ids (`update/notify.rs`, `notify.rs`) and the slash-command logging id are separate, Telegram-specific, and converted at their own boundary.
2. **The encrypt/decrypt seam is placed but empty.** Telegram's `encrypt`/`decrypt` are identity pass-throughs (Telegram bots have no E2EE) with `encryption: false`. They return `T | Promise<T>` so async crypto (Matrix Megolm) can slot in later with no signature change. There is deliberately **zero crypto code and zero Matrix code** — the actual Matrix adapter + E2EE are parked for the community discussion in issue #154.

## Invariants

<a id="inv-10"></a>
### 10. Channel-specific behavior belongs in the channel layer, not in personas.

Brevity for voice replies, formatting for Slack, etc. should be appended to the system prompt at the channel boundary (see `VOICE_REPLY_INSTRUCTION` in `app/engine/src/channels/prompts.rs`, passed via `runTurn`'s `systemPromptSuffix`). Putting "be brief on voice" in a persona's BOOT.md/SOUL.md throttles text replies too — and persists across all the persona's contexts where verbosity is fine. Channel-layer suffixes are scoped to the turn that needs them.

<a id="inv-11"></a>
### 11. Reply modality is mirror-input by default, with a per-message text override available.

`processChatMessage` in `app/engine/src/channels/daemon_telegram.rs` picks the wire format (sendMessage vs sendVoice) via `replyModalityOverride()` from `app/engine/src/audio.rs`: when the user's message (post-STT, so voice transcripts count) contains an explicit directive like *"reply in text"*, *"no voice"*, or *"send a voice note"*, that wins; otherwise modality mirrors input. The override is parsed by a small, deliberately conservative regex set — anchored on reply-verbs and unmistakable shorthand, no bare-noun matches ("text message to John" must not trigger). Voice is still capped by `ttsSupported(config)`: an override asking for voice when no TTS provider is configured degrades to text gracefully, same as the original no-TTS fallback. If you extend the regex set, add cases to `replyModalityOverride` in `app/engine/src/audio.rs` AND to the three end-to-end scenarios in `app/engine/src/channels/telegram_bot.rs` (voice-in→text, text-in→voice, text-in→voice-without-TTS).

<a id="inv-13"></a>
### 13. The narration/streaming loop is DUPLICATED across the two chat channels — gate both.

`app/engine/src/channels/daemon_telegram.rs` (Telegram) and `app/engine/src/channels/daemon_phantomchat_live.rs` (PhantomChat) each carry their own near-identical streaming accumulator + segment-send state machine (the narration coalescing itself is shared — `createNarrationController` in `channels/streaming.rs` — but the loop that feeds it and publishes segments is written out in full in both files); PhantomChat *mirrors* the shared turn loop rather than calling into it. Any change to how interim progress bubbles are emitted (the `/chattiness` gate is the current example — a `resolveNarrationEnabled()` call right before `createNarrationController` in both files) must be applied in **both** files or half of it silently doesn't work. There is no marker in the code: grep for `createNarrationController` to find both copies. Scope is Telegram + PhantomChat only — the editor (ACP) surface is deliberately left untouched. Per-conversation overrides live in `app/engine/src/turn/chattiness.rs` (JSON under `xdgStateHome`, mirroring `turn/coder_swap.rs`). See issue #243. The same duplication covers the post-turn **"never switch into voice once text has streamed"** guard: both files must gate it on bubbles that were actually PUBLISHED (`narrationBubblesSent` / `finalBubblesSent`, counted where they are sent), never on `consumedReplyChars`. A tool boundary consumes the pre-tool text whether or not anything went out, and a voice-out turn publishes no text at all — so the character count downgraded every voice-in reply that narrated before a tool call to text, silently, on PhantomChat only. Pinned end to end by the `phantomchat reply modality` tests in `app/engine/src/channels/daemon_phantomchat_live.rs`. The same duplication covers **what a voice-out reply SPEAKS**: both files record `streamedReply.length` at every TOOL-BACKED `progress` chunk — one carrying `chunk.tool` (`toolBoundaries`). Tool-less `progress` (the runner's raw non-JSON stdout lines) is liveness, never a boundary: as one it split the answer and voice dropped the text before it (#688); `narrationStreamGate` and `turn/resume.rs` follow the same contract and synthesize `resolveSpokenReply(...)` (`channels/streaming.rs`) — the text after the last tool, or the last stretch between tools that said something when nothing follows the last one — never the whole `fullReply`. `toolNarration: false` only removes the prompt instruction; models narrate anyway, and synthesizing `fullReply` read every pre-tool line aloud (Lena on PhantomChat, 2026-10-21). A recovery reply is spoken whole, and a harness-reformatted reply (prefix mismatch) falls back to the whole reply: duplication beats silence. Pinned by the voice-out tests in `app/engine/src/channels/telegram_bot.rs` and `app/engine/src/channels/daemon_phantomchat_live.rs`, and by the `resolveSpokenReply` unit tests in `app/engine/src/channels/streaming.rs`. A voice-out answer is **one voice note**: both files synthesize `voiceNoteSegments(...)` (`channels/streaming.rs`), which splits only past the TTS request limit (`VOICE_NOTE_MAX_CHARS`), never every few sentences — the old `voice_max_sentences` knob turned one answer into a run of voice bubbles and is gone (a leftover key in `config.toml` is ignored). In a PhantomChat **group**, an @mention inside audio wakes nobody, so the voice path runs `splitSpokenHandoff(answer, names)` with every member name except the person being answered and us: the reply from the first paragraph that @mentions one of them to the end goes out as TEXT (whole-handoff rules and the unmatched-mention notice apply), after the voice note; only the text before it is spoken. Pinned by the `voiceNoteSegments` / `splitSpokenHandoff` unit tests and the group voice-out handoff test in `app/engine/src/channels/daemon_phantomchat_live.rs`.

<a id="inv-14"></a>
### 14. ACP has TWO scopes — a workspace and a thread — and history must only ever load into the thread one.

`app/engine/src/acp_session.rs` derives both: the WORKSPACE key `acp:<sha256(cwd)[0..12]>` (stable per project directory) and the CONVERSATION key `acp:<cwdhash>:<threadid>` (stable per editor thread). Turn history is keyed on the **conversation**, so a new thread starts empty. This is load-bearing, not cosmetic: the conversation used to be keyed on cwd alone, so every "new" editor thread replayed the previous thread's turns **as USER messages** — a fresh thread opened onto a trailing queue of *"open a PR…" / "Go."*, and the model, reading the last thing the user had apparently asked for, went off and did unrequested work with nothing visible in the editor to cancel. If you touch the keying, keep the two scopes distinct and never widen the conversation key back to the workspace. Workspace-wide context is supplied *instead* by `acp_briefing.rs` — prior turns rendered into a **system-role** block explicitly framed as finished sessions with void approvals, via `recentTurnsForConversationPrefix` in `app/engine/src/memory/store.rs`. **Role is the whole mechanism**: the same bytes as `user` turns are live instructions; as a system briefing they're inert reference. Don't "simplify" the briefing back into history injection. The thread id rides inside the opaque sessionId (`acp_<cwdhash>_<thread>`), so `session/load` resumes a thread verbatim; legacy tokens with no thread segment still resolve to the old cwd-wide conversation, so pre-existing threads keep their history.

<a id="inv-15"></a>
### 15. Slash commands on the ACP surface must be dispatched OUT OF BAND, ahead of the serial request queue.

`app/engine/src/acp_commands.rs` owns the allowlist (`/stop`, `/reset`, `/status`, `/harness`, `/help`) and delegates *behaviour* to the same `handleSlashCommand` in `app/engine/src/channels/commands.rs` that Telegram uses — don't reimplement it. The dispatch point in `acp_server.rs` is the part with a trap in it: `/stop` exists to kill the long-running prompt that is **currently blocking the queue**, so queueing it behind that prompt means it only fires once the turn it was meant to cancel has already finished. Route it out of band, the same exemption `session/cancel` already has. Commands are also advertised **per session** — an `available_commands_update` notification (`acp_protocol.rs`) sent on both `session/new` and `session/load`, *not* in the `initialize` result — or the editor's `/`-menu is empty and users can't discover them. If you add a session-creating path, it must send that notification too. The allowlist is enforced in the ACP module *before* delegation, so this surface can't silently inherit a new Telegram-only command; `/update` and `/restart` are deliberately excluded (they bounce a service whose lifecycle the editor owns). Anything not on the list must fall through to the harness — personas define their own slash-isms, and a prompt that merely starts with `/` (a path, a regex) must not be swallowed.

<a id="inv-16"></a>
### 16. `/status` live probes must stay bounded — a dead provider must never hang the diagnostic.

`app/engine/src/channels/status_probes.rs` runs the fresh-on-every-call subsystem probes (Telegram `getMe`, ACP editor connectors, memory/embeddings backend, voice provider + key validation) that `handleStatus` in `app/engine/src/channels/commands.rs` awaits before rendering `/status`. Because `/status` is what you reach for when something is broken, the whole fan-out is capped by a single shared wall-clock deadline (`PROBE_DEADLINE_MS`, ~5s): it's threaded into every client that accepts an `AbortSignal` (so the socket is actually cancelled — no #135-class leak) **and** raced in `gatherStatusProbes.settle` as a hard cap in case a client stalls before its fetch or ignores the signal. If you add a probe, give its client a `signal` param and thread `deadline` through it; a bare `await someFetch()` with no timeout re-opens the exact wedge this guards against. The deadline is injectable via `StatusProbeDeps.deadlineMs` purely for tests. Probe output is **user-facing** (the `phantomchat: npub…` line and the probe block both render in the reply), so any change to what `/status` prints must update the `/status` rows in `README.md` (both the Telegram command table and the editor-commands table) — this is the concrete case of the "user-facing change ⇒ README + AGENTS" rule in [AGENTS.md](../../../AGENTS.md).

<a id="inv-57"></a>
### 57. Relay write quarantine is minute-scale and actively recoverable; publish confirmation is a quorum.

`RelayHealthTracker` excludes repeatedly dropping or slow relays from WRITES for a jittered 3-minute base, doubling to a 15-minute cap, but never narrows READS and never lets the publish set fall below `MIN_PUBLISH_RELAYS`. The inbound catch-up cadence offers at most one warm-spare `{ids:[knownEvent]}` probe per jittered minute; publish traffic never schedules probes, and a successful read probe releases only a dropping quarantine. A SLOW quarantine serves its span because reading an old event does not measure current publish-accept latency. `verifyStored` still records every target relay independently, but delivery logging is aggregate: at least two verified copies logs `delivered via N relays`; fewer than two keeps a truthful loud warning. The pass remains detached from sending. Tests: `app/engine/src/channels/phantomchat/relay_health.rs`, `app/engine/src/channels/phantomchat/relay_session.rs`. Native R5 `channels/phantomchat/relay_health.rs` mirrors the health policy against recorded TypeScript traces, exposes the unchanged read target set separately from publish targets, and keeps recovery probes on a single in-flight cadence with confirmed event ids. The policy owns no timers or sockets; the relay transport must supply fresh jitter, finish probes on every terminal path, retain warm read subscriptions and feed per-relay read-back results. Native socket transport and its delivery acceptance remain required before R5 is complete.

<a id="inv-82"></a>
### 82. OpenCode consumes Phantombot as a MODEL via an `aisdk:` provider module, never as an ACP agent (issue #699).

`opencode acp` makes *OpenCode* the agent that Zed/JetBrains spawn; it never spawns an ACP client, so there is no setting that points OpenCode at `phantombot acp`. The integration inverts the direction: `phantombot acp install opencode` writes `providers.phantombot` into OpenCode's `opencode.json` and points `package` at a provider module shipped inside this binary (`app/engine/src/acp_opencode_provider.mjs`, embedded by `app/engine/src/acp_opencode_asset.rs`), which spawns `phantombot acp --persona <model id>` per conversation over stdio. No daemon, no port, no token — it works while the service is down, and the trust boundary is process ancestry, exactly like Zed.

**The specifier must start with `aisdk:`.** The obvious registration — `package: "file://…"` exporting `model()` — cannot work, and fails with a message that reads like a bug in our module: OpenCode validates the returned value with `LanguageModelSchema`, which is `instanceof LanguageModel` against a class inside its own binary, and an external `file://` module cannot import `@opencode/ai` (verified on v2.2.0: every such specifier fails to resolve). The `aisdk:` prefix routes the package through `opencode.provider.dynamic`, which imports the module, takes the FIRST export whose name starts with `create`, calls it with the flattened `settings`, and expects `languageModel(id)` returning a plain duck-typed AI SDK `LanguageModelV3`. So the module exports exactly ONE `create*` symbol — a second one makes the choice order-dependent and silently breaks every model (asserted in `app/engine/src/acp_install_opencode.rs`).

Two provider behaviours are load-bearing rather than stylistic. **Only the unseen turns are sent:** OpenCode replays the whole transcript on every request while Phantombot owns the conversation server-side, so a full replay double-counts history; the module prefix-matches the incoming user turns against what it already sent. **A transcript that does not extend a known conversation starts a new ACP session** — an edited earlier message must never be fed into the thread it was edited out of. Identical openings remain ambiguous (there is no session id on the wire); the whole transcript is compared, not the first message, so the ambiguous case is narrow. OpenCode's session-title requests are answered locally: it asks the same model to name the conversation using the first user message as the prompt, so forwarding that would spend a real turn, write a bogus memory row, and poison the prefix matching (its prompt is a prefix of the real first turn).

Settings reach the factory under `providers.<id>.settings` (**not** `options`, which is the v1 block's key and is silently ignored by v2) — that is where the installer bakes the absolute binary path, since GUI-launched editors on macOS and Windows have a minimal `PATH`. Tests: `editors/opencode/tests/provider.test.ts` (translation, dedupe, fork, cancel, child death, missing binary), `app/engine/src/acp_install_opencode.rs` (JSONC merge, idempotency, abort-on-malformed, v1-key warning).

<a id="inv-83"></a>
### 83. The OpenCode provider persists its thread TOKEN — never the transcript — and a cold registry RELOADS it instead of minting a new thread (issue #710).

The ACP server keeps no session map by design: `mintSessionId` embeds the thread in the token and `conversationForSessionId` re-derives the conversation key from it, so `session/load` on a token issued by a *previous* child replays the thread verbatim out of the phantom's own memory store. The provider's `runtime.conversations` map is the only place that pointer lived, and it is process memory — so every provider restart (OpenCode restart, reboot, upgrade, `acp install opencode`, a model switch that spawns a new runtime) turned every existing thread into "brand new" and sent the newest turn alone: the user saw a full thread on screen and the phantom answered "what are you referring to?".

The token is therefore written down per persona and spawn identity, under `$XDG_STATE_HOME/phantombot/opencode-provider/<persona>.json` — one record per thread holding `{ key, token, digest, length, touched }`, where `digest` is a sha256 over `${role}\0${text}\0${mediaKey}` lines and `length` is how many entries it covers. Never text, never attachment payloads: a picture's base64 must not be pinned to disk by a resume pointer. On a cold start the provider resumes on the longest record whose digest the incoming transcript *extends* — the same prefix rule `continuesConversation` applies in memory — and falls through to `session/new` for a fork, an edited turn, or two records that match equally well (ambiguity must never be resolved by picking a winner).

Three consequences are load-bearing. A token the server refuses is dropped immediately, or every later turn pays for the same rejected attempt. The record is deliberately NOT pruned when `evictConversations` drops the in-memory entry — that record is the whole reason an evicted thread can come back. And the create path writes the record before the turn runs, so a crash on the first turn does not lose the thread.

Seeding a recap (first ask + the last N turns, char-capped, framed as context only) is defence in depth for the cases persistence cannot cover: a corrupt or absent state file, another machine's thread, a genuinely forked transcript. It is gated on the transcript carrying at least one ASSISTANT entry, so a brand-new chat — always exactly one user entry — can never inherit another thread's words; that gate is the same leak `continuesConversation` refuses to make. Tests: `editors/opencode/tests/provider.test.ts` (restart resume, digest fork, refused token, loadSession fallback, recap seeding, never-seed guard, on-disk ambiguity).

Voice model control messages (`phantomchat-voice-models`) are handled before chat ingestion, with the existing local-tools control tag for old-engine compatibility. Freshness, a configured principal allowlist, rumor deduplication, bounded serialization and shutdown draining apply. These model-only messages never change a remote endpoint or move credentials across the relay; providers/keys must already be configured in that runtime. No tools or LLM turns run on this path.

<a id="inv-87"></a>
### 87. A hold notice reaches the owner's other open threads OUT OF BAND — a count in groups, never a turn, never a DM (issue #768).

`app/engine/src/turn/hold_relay.rs`. The screen appends to `<personaDir>/hold-notices.jsonl` only AFTER the DM was delivered; each long-lived reader (Telegram engine, PhantomChat server, TUI session, ACP server) keeps a `HoldThreadRelay` and polls it. Four rules are load-bearing. **Never write a relayed line to `turns`:** the model would read it back as its own reply in that thread. **Groups get a count only** (`groupHoldLine`): a group has other members, and the DM carries what was held. **A thread is open only because the OWNER was active in it** in the last 60 minutes (`touch` on a principal-authenticated / trusted-tier group message), never because a stranger wrote in it, and owner DMs are never relayed into (they already got the notice). **A PhantomChat group's recipient set is the rumor's member list PLUS the sender** — the list never includes the sender, so the owner would be the one member not told. Delivery is opportunistic: a failed send is swallowed, a restart starts a fresh cursor and never replays. ACP cannot be pushed into from outside, so it streams the line into the reply in flight or opens the next reply with it. Tests: `app/engine/src/turn/hold_relay.rs`, the "hold relay" blocks in `app/engine/src/channels/telegram_bot.rs` and `app/engine/src/channels/daemon_phantomchat_live.rs`.

<a id="inv-90"></a>
### 90. A PhantomChat group the human principal is in is a TEAM: its members are trusted there, and a phantom wakes another phantom only by @mention, within a fixed handoff budget a human refills.

**An @mention is an actionable handoff, not a courtesy.** The teammate envelope
never requires mentioning reviewers on every reply. A phantom-woken turn replies
with exactly `SILENT` when nothing remains owed. Only that bare token, alone
after the last tool boundary, is silence. Case, brackets, quotes, emphasis and a
trailing stop are tolerated (`app/engine/src/turn/orchestrator.rs`, shared with reactions); any
other word makes it prose, which is delivered. The boundary belongs to the
harness that SERVED the turn (`done.finalSegment` from `runWithFallback`): a
failed harness's stream neither hides a fallback's token nor silences its answer.
An interrupted earlier pass's trailing text blocks silence only when the final
pass ran no tool; once it runs one, that text is pre-tool narration like any
other, and a bare token after it is silence.
Empty/whitespace output
retains ordinary coder-swap and outer-fallback recovery, including failure
records when every harness is empty. Errors and cancellation keep their existing
behavior. Human messages and DMs never interpret the token. The channel buffers
phantom final text until completion so no partial token becomes a bubble or
voice note; tool narration still works, with a bare token suppressed there too.
`runTurn` replaces intentional silence with `[Completed without a reply.]` in
history, keeping the control token out of replay. Typing clears in `finally`.

**A handoff is one message.** Mentions are read per message, so a reply split into
bubbles would wake the teammate with only the bubble holding the `@name`. In a
team group with another phantom the final text does not stream: it is held until
the answer ends or a tool starts, then sent whole if it mentions a phantom
(`isWholeHandoff`) and in ordinary bubbles if not. Narration stays its own
message. Above `MAX_WHOLE_HANDOFF_BYTES` (8,000 UTF-8 bytes, kept well under the
NIP-44 cap) a handoff is split like any reply. Not covered: a phantom-woken
turn's pre-tool text is narration, whatever it mentions.

**The sender's own handoffs are noted before they are published.** Every sender of
a group message (a live reply, `group post`, a background report) first writes a
note in the persona's `phantomchat-handoffs/` (`own_handoffs.rs`). The listener
puts those notes in the group's budget before it judges the next live message,
by the rule teammates apply on receipt, and removes them once that message is
delivered. A message is judged as of its first arrival at this host, also when a
failed delivery makes it come again after newer ones: later handoffs, ours or a
teammate's, are neither held against a teammate nor refilled by a person, and a later
refill does not wake one that was over the budget. Never order by the sender's timestamp, whose clock can be
hours off, nor by this host's wall clock, which can be set at any moment: notes and
arrivals both carry the same raw monotonic reading (`moment.rs`). Never convert one to
an `Instant`: a pause between reading two clocks would move it past a refill. Never count from the relays' copy of our own message: a teammate's
answer, or a person's refill, can arrive before it. Never count in the sending
process alone: a background run does not share the listener's budget.

**Queued text phantom handoffs coalesce per conversation.** When one reaches the
front, text phantom handoffs already waiting are independently gated for
team membership, explicit mention and the handoff cap, then the accepted
messages enter one prompt oldest first, each with its own sanitized sender.
Teammate chatter that does not mention this phantom (narration, the earlier
bubbles of a split reply, a handoff to someone else) cannot wake it, so it does
not split a batch: between two handoffs it is inlined in arrival order, labelled
as context, truncated and capped like the catch-up preamble, with no added reply
recipients, and a handoff it makes to someone else still spends the budget in
order. Chatter after the last waiting handoff stays queued, because it may open a
handoff still arriving. An own message or a non-member's is never chatter.
Reply recipients union the rumors and their senders so every requester is covered.
The model is told to act on current state and preserve distinct requests because
later evidence may settle an earlier request. Each handoff still consumes one
budget unit; the pause notice remains once per exhausted episode. Profile refresh happens before consuming followers so a cached bot that is now
human retains its own turn and barrier. Human messages, and media that mentions this phantom, are barriers; no batch crosses them or another conversation.
Existing human interrupt/flush rules remain. Each accepted message appears once
in the turn input/history and once as delivered group context. Group receipts
retain their existing per-member client mechanism; DM receipts are unchanged.
Tests: the `team group` cases in `app/engine/src/channels/daemon_phantomchat_live.rs` and
explicit-silence, empty-failure, and real Pi subprocess regressions.

**A group turn is told where it is.** Every trusted turn in a team group gets a
block in its channel context (`channelDetail`, rendered by
`app/engine/src/channels/group_context.rs`): the group's name, each member with the exact
`@name` that wakes it, members added or removed since this phantom's last turn
there, and any `@name` its previous message used in vain. A human sees all of that
on screen; a phantom that does not know its picture is stale will not think to
look, so it is pushed and there is no members command. The block is volatile: it
never enters the user message or the stored history. Rules that must hold. **The
name is read only from a control message an allow-listed HUMAN signed**
(`noteGroupName`: create, add, rename), newest event first, the same rule as the
roster. **Control traffic is dropped on its tag before any parse**; it never runs a
turn or joins the catch-up buffer, and its only p-tag is the recipient, so it must
never reach `noteTeamRoster` (a membership control's member list comes from its
signed payload, through `noteTeamMembership`, never from its p-tag). Names are other people's text: one capped line,
control characters and brackets removed, stated as a label. A member without a
resolved profile is "not identified", never the principal. The name and the
last-shown members live in `<personaDir>/phantomchat-groups.json`
(`channels/group_state.rs`), best-effort; an existing group's name is unknown until its next
add or rename. None of this decides trust or who can wake whom.

**A phantom is told how PhantomChat works.** Every trusted PhantomChat turn
carries `PHANTOMCHAT_INSTRUCTION` and every trusted group turn also carries
`PHANTOMCHAT_TEAM_INSTRUCTION` in its system prompt (`app/engine/src/channels/prompts.rs`):
who wakes whom, that an @mention is a handoff, the budget, what a missed message
does, and which paths may post into a group — a reply to a turn, a task loop
bound to that group (`task add --group`, `tasks/tick.rs`), or `phantombot group
post` from a trusted turn; nothing else posts there, and a group-bound loop
stops itself when the group is deleted or the phantom is removed from it. A loop
fire whose final text is the `SILENT` token posts nothing. The
long form is
`phantombot phantomchat --guide`. These ship with the code so a phantom never
learns the rules from a note that has drifted: **when you change a rule in this
invariant, change those strings in the same PR.** A relay (untrusted) turn gets
neither. The budget is interpolated from `PHANTOM_HANDOFF_BUDGET`, and
`app/engine/src/channels/phantomchat_greet.rs` pins the wake claims against routing, plus the handoff size cap, the restart/catch-up windows and the cases where an unmatched mention gets no notice.

**A phantom asks, the principal's app changes the group.** `phantombot group
add|remove|rename` (and `pbot_group`) never edits a group itself: membership and
info are admin-only on every PhantomChat device. It sends a request (tag
`phantomchat-group-request`, `app/engine/src/channels/phantomchat/group_requests.rs`) to the
principal(s) only, and the app checks the rules and makes the change as admin
(phantomchat `docs/GROUP-REQUESTS.md`): only Phantom contacts are added or
removed, never a person or the admin; on its own initiative a phantom renames only
a session, and never once a person chose its title. With `asked` (the principal
asked for it in that conversation) the app also renames a group or a person-titled
session, and records the result as the principal's title. An `ok` from any principal wins; silence is reported as
the app being offline (exit 3). Trusted turns only, like `phantombot device`. A
member change the app made is announced in the group by the phantom, with no
`@`, so it wakes nobody. The channel drops these rumors on their tag before the
turn pipeline. Tests: `app/engine/src/channels/phantomchat/group_requests.rs` and the
`membership` cases in `app/engine/src/channels/daemon_phantomchat_live.rs`.

**A session is told when to retitle, not left to remember.** A prompt line alone
("rename at about your third reply") was skipped in practice, and waiting for a
2nd turn left the default title up for as long as the first turn ran, so the
group block adds `- Retitle due:` on this phantom's turns
`RETITLE_FIRST_TURN`..`RETITLE_LAST_TURN` (1..2) in a session, asking for the
rename before the turn's work, while the title is still the one it had at the first nudge
(`GroupStateStore`: `kind`, `turns`, `nudgedName`). The class comes from the
principal's `group_create` (`groupKind`); a conversation with no recorded class
counts as a session only when it holds exactly the principal and this phantom. Any
title change ends the nudge, and the app's own title lock stays the authority, so
the worst case is one refused request. Tests: the `retitle:` cases in
`app/engine/src/channels/daemon_phantomchat_live.rs`.

**A mention that matches nobody is reported, not swallowed.** After a team-group
answer, `unmatchedMentions` posts one notice in the group and tells the phantom's
next turn there. It is narrow on purpose (a false notice is noise for the whole
group): only a name opening a line, in the closing run of mentions, or starting
with a phantom member's name, outside code, quotes and links, and never while a
member is nameless. The notice contains no `@`, so it wakes nobody and spends no
budget.

`app/engine/src/channels/daemon_phantomchat_live.rs` (`noteTeamRoster`, `isTeamMember`, the bot gate in `handle`) + `matchAtMentions` / `PHANTOM_HANDOFF_BUDGET` in `app/engine/src/channels/routing.rs`. PhantomChat only; Telegram keeps "a bot never answers a bot". Load-bearing rules: **membership is read ONLY from what an allow-listed HUMAN signed**: a group message (the rumor's p-tags plus the sender), or a LIVE membership control (`noteTeamMembership`: a `group_create` / `group_add_member` carrying the full list, which must include that principal, or a `group_remove_member` naming one member) — never from a phantom's message or control, never from the group id, never from a control read back from history (an older list could land after a newer one), so a stranger cannot join by building a group that names the principal. A change made in the app (a tap, or a phantom's `phantombot group` request the app carries out as admin) takes effect when its control arrives; a principal's next message still rebuilds the roster from its p-tags. **Roster changes are ordered by their own time, not arrival**: live is not new (relay lag, reconnect backlog), so a member list older than the one held is dropped, and a member removed at or after a list's time stays off it (ties go to the revocation) — an old add can never restore a removed phantom, or make a group a team again after our own removal. **Egress reads the roster at send time, ordered by the message's own instant (issues #829, #830)**: a member list applied after the message that started the turn is the newer authority, so the reply is wrapped for the current roster — a member added mid-turn (`pbot_group add`, then an @mention in the same reply), or added while the message waited in the coalescer or the per-peer queue, must receive it; otherwise it goes to the inbound p-tags ∪ the requester(s), so a batched phantom handoff answers its requesters rather than the whole room. A member the roster records as removed is never resurrected by a stale inbound list. The membership control resolves the profiles of the list it applies, so an added phantom is known as a bot at once; and the hold that keeps a handoff whole is latched per text segment — a membership change mid-segment holds only what has not been sent yet, never re-sends what has; and latching the hold ON when the splitter still buffers an unsent partial line (nothing emitted, but a chunk was pushed through) resets the splitter, so the boundary's full re-push does not double the buffered prefix. **Team trust is scoped to that conversation**: the member's DMs, reactions and other groups stay dropped. **A phantom wakes only on an explicit `@name`** — naming in passing ("Kai and Omar approved") is not a handoff — and a phantom's wake never moves `lastAddressed`. **The budget is a runaway guard, not a pacing limit: a constant of 10,000, not a setting** (60 when it shipped; the principal raised it 2026-12-21 so a multi-day autonomous job — author, review, fix, merge across many PRs — never pauses for a human, the thanks/ack loop it was sized against being fixed at the source by #814 and never seen again since). Every phantom counts every handoff it sees (its own at send time, because the channel skips the live self-copy), any human message resets it, and over budget the woken phantom posts one pause notice and runs no turn. A non-principal speaker is named in the turn input so the model never mistakes a teammate for its principal; that name is self-asserted, so it goes through `sanitizeEnvelopeField` and cannot close the bracket to forge a principal envelope. **Name vouching follows the same scope**: a team member's kind-0 name is shown only in THAT team's group, never in another group it shares. **Team trust never opens a hold-notice thread** (invariant 87): only an allow-listed sender's own message does. Tests: the `team group` and `group context` cases in `app/engine/src/channels/daemon_phantomchat_live.rs`, and `app/engine/src/channels/group_context.rs`.

<a id="inv-92"></a>
### 92. A phantom writes a PhantomChat card only to readers whose app said it can draw one, and a card action is the sender's own input, never a browser-side tool call.

`app/engine/src/channels/openui.rs`, with its wiring in `app/engine/src/channels/daemon_phantomchat_live.rs` (`cardCaps` and `cardsAllowed`) and `daemon_phantomchat_intake.rs` (step 7b). The PhantomChat app puts `["caps","openui:1"]` on the **inner** rumor of every message it sends. A turn gets `PHANTOMCHAT_CARDS_INSTRUCTION` only when all of these hold:
- the turn is trusted;
- the reply is text, not voice;
- the latest message from **every** human in the conversation had the tag. In a DM that is the sender; in a group it is the sender plus every non-bot member, and a member we have never heard from fails the check.

The latest message is decided by the message's own instant (`groupMembersAt` in a group, `sentAt` in a DM; never arrival time when either exists), so a message delivered late can't reopen a closed gate. When the gate is closed, `sendBubble` cuts any card to its summary (`stripOpenUiCards`). A spoken reply is always stripped (both the PhantomChat and Telegram voice paths, including their text fallbacks), and so is every non-PhantomChat channel (the Telegram turn loop).

An `[openui-action:<base64 json>]` last line is always removed from the text (`extractCardAction`, `daemon_phantomchat_intake.rs` step 7b). A valid one becomes a `[Card action: …]` payload on the turn. It has exactly the sender's tier and never widens it: an untrusted sender's action is still untrusted and still screened. Payloads that are malformed, over 4 KB or of an unknown version are dropped while the readable text is kept.

What the instruction asks for is **card-first** (#834): structured content (status, PR/pipeline/deploy stacks, comparisons, numbers) goes in one card, a choice the phantom needs back is offered as buttons, and the prose is a one- or two-line summary placed before the card. Small talk and one-line answers stay plain text, typing a reply always works in place of a button, and an @mention handoff stays outside the card. Card-first only changes the wording of `PHANTOMCHAT_CARDS_INSTRUCTION`; it never opens the gate above. A voice turn still gets no cards instruction at all (`!willReplyWithVoice` in `cardsAllowed`), pinned by the voice-override case in `app/engine/src/channels/daemon_phantomchat_live.rs`, which fails if that guard is removed.

The splitter (`channels/stream_segmenter.rs`) holds an `openui` fence whole up to `OPENUI_FENCE_MAX_CHARS`.

The component set ("phantom cards v1") is shared with the PhantomChat renderer and PhantomOps' gateway, so change all three together (`docs/how-to/phantomchat-cards.md`).

Tests: `app/engine/src/channels/openui.rs` and the `phantomchat cards (OpenUI)` cases in `app/engine/src/channels/daemon_phantomchat_live.rs`.

<a id="inv-105"></a>
### 105. A PhantomChat reply with more than 50 words outside its card is made a card before it is sent, and a rewrite that fails sends the reply as it was written.

`app/engine/src/channels/card_style.rs`, called from `app/engine/src/channels/daemon_phantomchat_live.rs` through `LiveReply::rewrite`. The instruction asks for cards and models still write walls of text, so the limit is counted in code. Words in code blocks and cards do not count. Load-bearing rules:
- **It never opens the gate of [invariant 92](#inv-92).** Only a turn that was offered cards is checked, so voice, untrusted turns, Telegram and older apps are untouched.
- **It never loses or delays a message for long.** One 60-second budget covers every attempt. No answer, an unusable answer or a stopped rewrite sends the original. A new message or `/stop` ends only the rewrite (`ActiveTurns::start_finishing`), not the finished turn.
- **It never cools a harness.** A slow rewrite must not bench the model that answers the next message, so every failure is a `fall_through`.
- **It is tool-less**, and its answer is checked: a complete card, a summary, the same links, the same code blocks word for word (a reply with a fence inside a quote, or with code by indentation, is never rewritten; an indented line counts as code unless it is an item nested in a list), no figure or mention the reply did not have (an email address is not a mention), and every `Button` and `Form` line unchanged. Only figures of two or more digits are compared, so "3 items" turned into "5 items" passes. The check cannot catch a changed meaning either, so keep the instruction strict.
- **A handoff keeps its words**, and so does text the person asked for in full (the rewriter answers `KEEP`), and a reply part of which is already on screen.
- **Memory keeps the reply the model wrote**, not the card.

A scheduled group report is not checked: its instruction already asks for a card with a one- or two-line summary.

Tests: `app/engine/src/channels/card_style.rs` and the "wall of text" cases in `app/engine/src/channels/daemon_phantomchat_live_tests.rs`.

<a id="inv-93"></a>
### 93. The PhantomChat activity bubble never carries a tool's raw arguments: only the model's redacted step description, a fixed phrasebook line, the kind, the program or tool name and a file basename, and only to readers whose app said it can draw it.

Tool lines are built in `toolActivityLine` (`app/engine/src/channels/activity.rs`). First choice is `ToolCallDetail.description`, the one-line description the model wrote for the call (claude's Bash `description`), passed through `safeDescription`: `redactForLog`, control and markup characters stripped, clipped to 60 characters. On the embedded pi engine (native/pi harnesses) the model can write one too: `app/engine/src/native/tools.rs` re-registers pi's own `bash` with an optional `description` field (off in sandboxed turns). Without a description, an `execute` call whose program (and subcommand) is in `PHRASEBOOK` (`app/engine/src/turn/tool_note.rs`) shows that table's fixed string ("Checking a PR"): lookups are exact matches on the words after the program and the shown text is always the table's own value, never a word from the command. Shell keywords (`for`, `do`, `if`, `then`, `while` …) and loop headers are skipped, never shown as the program; a `case` statement says nothing. Otherwise the line comes from `kind` plus `program` (`programOfCommand` in `app/engine/src/turn/tool_note.rs` keeps only a bare identifier such as `gh`, never an argument or path) or a location's basename, then the generic "Running a command". Vault runs never show the model's description or the secret names, only "Running <program> with vault secrets". Lines never read `title`, because it holds raw arguments such as commands, URLs and tokens. Note and decision lines are text the model wrote before a tool (the same text a narration bubble used to carry), clipped and passed through `redactForLog`.

The gate has the same shape as cards (#92): the turn is trusted, woken by a human, the reply is text, and every human reader's latest message carried `activity:1` in its `caps` tag. Only then does the turn swap `PRE_TOOL_NARRATION_INSTRUCTION` (`toolNarration: false`) for `ACTIVITY_INSTRUCTION`, route pre-tool text into the bubble, and hold every segment until a tool boundary or the end of the turn, so narration never streams into the chat. When the gate is closed, narration behaves exactly as before.

Each update is an ephemeral kind-20002 event per reader, its content NIP-44 encrypted to that reader. The relay sees ciphertext only.

Tests: `app/engine/src/channels/activity.rs` and the `phantomchat activity bubble` cases in `app/engine/src/channels/daemon_phantomchat_live.rs`. Contract: `docs/how-to/phantomchat-activity.md`.

<a id="inv-96"></a>
### 96. A phantom's PhantomChat profile carries its version, update ring and principal TAGS — never a principal pubkey — and the app's built-in engine says it is built in.

`app/engine/src/channels/phantomchat_profile.rs`, published from `app/engine/src/run_cli.rs` and `app/engine/src/engine/phantomchat.rs` through `publishProfile`. The kind-0 content has a `phantombot` block: `version` (the running `VERSION`), `channel` (`stable` or `preview`, the host's update ring), `embedded` and `principals`. The PhantomChat app compares the version with the newest release on that ring and shows an Update pill that sends `/update`; a bot profile with no block (a PhantomOps agent, any other bot, or a phantombot from before this one) never gets a pill. Load-bearing rules: **principals are tags, never pubkeys** — `principalTag(bot, principal)` = sha256 of `phantombot-principal-v1:<botHex>:<principalHex>`, so the app can check its own key, a relay reader cannot list who runs which phantom, and one principal's tags on two phantoms do not match. The domain string is pinned in tests and hashed the same way by the app: changing it removes every pill. **The block is republished on every start** (kind 0 is replaceable), which is what makes a finished `/update` clear the pill, and **again after a TOFU commit**, when the first principal becomes known. **The built-in engine publishes `embedded: true` and no principals**: it refuses `/update` and updates with the app. Tests: `app/engine/src/channels/phantomchat_profile.rs`.

<a id="inv-97"></a>
### 97. A PhantomChat "delete for everyone" reaches memory: the sender's OWN message is redacted from turns, the turn index, durable facts and the inbox — and the ledger that makes this possible stores a hash, never the text.

`app/engine/src/memory/ledger.rs` (the `inbound_messages` and `deleted_messages` tables), `app/engine/src/channels/message_delete.rs`, the `delete-notification` branch in `daemon_phantomchat_intake.rs` (step 5b), and the ledger wiring in `phantomchat/` (`recordLedger`, `quietEntry`, `recordContextLedger`, `deletedIdOf`, `reapplyDeletes`, `dropDeletedFromBuffers`, the `msg.deletion` branch of `route`).

The PhantomChat app's "Also delete for <peer>" sends a gift-wrapped `{type:"delete-notification", eventIds}` naming the sender's deleted messages by rumor id (`chat-api.publishMessageDeletions`). Load-bearing rules:

- **Hash, not text.** For each inbound message the server records the sender, every id the message is known by (app id, rumor id, and the app and rumor ids of an attachment the coalescer absorbed — `absorbedRumorIds`; the app deletes by rumor id), the conversation key, the newest turn id at that moment, and the SHA-256 and length of each RENDITION: the exact text block that goes into the turn it wakes (`turn`), or, for a group message the bot stays quiet on, its catch-up line (`context`, `formatGroupContextLine`). A second copy of every message would defeat the point.
- **Whole lines, first match.** A rendition matches only a whole-line block, and only the first one in the first user turn after its recorded turn id. A short message ("ok") never matches inside a longer line, and the same text sent twice redacts each message in its own turn. A redaction removes only that message's rows (`message_key`), never another message with the same text.
- **Only the sender's own message.** The ledger key is `(persona, sender, message_id)`; the sender is the cryptographic `rumor.pubkey`. Another member of a group cannot delete what someone else said. Any sender the auth gate admits may delete, and so may any current team-roster member: the notification arrives 1:1 (no `groupId`), so a non-allow-listed team member would otherwise fail the gate while their team-group message stays stored.
- **Redact the block, keep the turn.** One user turn can hold several messages; only the matching block becomes `[message deleted by the sender]`. Durable facts whose `source_turn_id` is a redacted turn are dropped. The turn index row is rewritten and its embedding dropped (`MemoryIndex.redactTurn` — the one place an id-keyed turn's text changes).
- **Cleanup is never lost.** The index rewrite and the inbox file removal are recorded in `redaction_cleanup` in the same transaction that redacts the turn and drops the ledger rows, and cleared only once they succeed. A transient failure is retried by the next delete and on server start (`drainRedactionCleanup`). Drains for one persona run one at a time and re-read the turns, and a row is cleared only at the generation the drain read — a later redaction of the same turn bumps it — so overlapping deletes in one turn never write stale text back or lose a retry.
- **Late deletes still land.** A delete writes a tombstone first. A message deleted while it waited in the queue runs no turn; one deleted while its turn ran is redacted when `handle` returns (`reapplyDeletes`, for the message and for every catch-up line the turn carried). A deleted quiet group message leaves every catch-up buffer at once, so it never reaches a later turn. The delete route also notes its ids synchronously (`deletedInProcess`) and every await-free buffer push and preamble build checks them, so a delete that lands before its message was buffered still keeps the line out.
- **A delete is never a turn.** It runs off the per-conversation chain, sends no reply, and bypasses the coalescer and the card gate (its rumor has no caps tag). Backlog deletes are honoured (the bot may have been offline); redaction is idempotent.
- **Attachments only inside the inbox root** (`isInside`). Nothing logs message text.

Not covered: the model already saw a message whose turn ran before the delete, and the assistant reply is left as it is. A summary that the nightly cycle wrote before the delete stays. A relay-tier message (re-rendered by `renderRelayMessage`) is not matched. Ledger rows expire after 90 days, tombstones after 7. User doc: `docs/how-to/channels.md` ("Delete a message for everyone").

Tests: `app/engine/src/channels/message_delete.rs`, the `delete for everyone` cases in `app/engine/src/channels/daemon_phantomchat_live.rs`, and the rumor-id merge case in `app/engine/src/channels/media_caption_coalescer.rs`.

<a id="inv-98"></a>
### 98. A PhantomChat secret (`vault-secret` envelope or `/secret NAME value`) never becomes a turn: only the trusted principal, in a direct chat, writes it to the vault, and the value appears in no turn, index, log or reply.

`app/engine/src/channels/vault_secret.rs`, step 7a in `daemon_phantomchat_intake.rs`, and `runVaultSecret` plus the `msg.vaultSecret` branches of `route` and the listen loop in `phantomchat/`.

Load-bearing rules:

- **Off the message before anything else reads it.** The channel takes the value off in step 7a, after the live-gate and before card parsing, the group routing and the coalescer. The `ChannelMessage` carries empty `text`. The listen loop routes it before the card gate and the group history buffer.
- **Live only.** A replayed backlog secret is dropped, so an old value never overwrites a newer one and a group backlog secret never reaches the catch-up buffer.
- **Owner, direct chat.** Only the `trusted` tier, not a bot, in a DM, may write. A secret in a group already reached every member: the value is dropped in the channel, and the server tells the sender in a DM to rotate it. A stranger on a locked bot is dropped silently. A phantom's `/secret` line is dropped silently too (its kind-0 is resolved first): no write, and no reply that could start a bot-to-bot exchange.
- **Name and value gate.** The name must be a valid env var name. Names that change how a process starts or where its traffic goes (`PATH`, `HOME`, `NODE_OPTIONS`, `LD_*`, `DYLD_*`, `GIT_*`, `SSH_*`, `NPM_CONFIG_*`, `PHANTOMBOT_*`, the proxy and CA variables, `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` and similar), config-owned settings and routing names are refused. A value over 16384 characters or with a NUL is refused (a NUL cannot live in a process environment). The vault injects every entry into the harness environment.
- **Vault only.** `storeVaultSecret` writes and reads back the persona vault and never touches `process.env` (one daemon can serve several personas; the vault is reloaded before each harness spawn). Logs carry the name and the result, never the value.
- **A note, not the value.** A note turn pair (`[secret NAME sent to the vault; …]`, `Saved NAME in the vault.`) tells later turns that the secret arrived.

Tests: `app/engine/src/channels/vault_secret.rs`. User doc: `docs/how-to/secrets.md`.

<a id="inv-108"></a>
### 108. A job's record is the only truth about it: every run reads it afresh, only the principal's own message or press decides for him, and a run that dies is reported by the runtime.

`app/engine/src/jobs/` (record, action layer, prompts), the job branches of `tasks/wake.rs`, `Intake::job_press` in `channels/daemon_phantomchat_intake.rs`, `by_principal` in `registry.rs`.

- **One loop, not two.** A job is woken by an ordinary `tasks` row with `created_by = 'job'`; `jobs.task_id` points at it. The row's own prompt is only a fallback for an engine that knows no jobs (after a rollback). Job and row change in one transaction.
- **Live prompt.** `jobs::prompt::run` is built from the record at the start of each run. Never copy the goal into something a run reads instead.
- **Sessions only.** `Place::session` refuses a group or a DM. A session whose app does not say its kind counts only when it has two members.
- **He decides, not a phantom in his name.** `start` with `go`, `answer`, `grant` and `resume` need a turn the principal's own message started. The channel sets that on the turn, and the turn registry carries it to the tool process: never read it from a prompt or an environment variable the model can set. A teammate's message, a scheduled wake and an untrusted turn are not him.
- **A press counts once, when it arrives.** It is recorded before the turn queue, then read again by its turn; the rumor id makes the second read the same press. Token, persona and conversation must all match. An answered or lapsed decision, and a press by anyone else, change nothing. A form never starts a job.
- **Silence never hides a problem.** `begin_run` finds a `run_started_at` that `end_run` never cleared: that run was cut off. The runtime posts one line per series of failures and backs off; a sleep that run had asked for still holds. A run posts its sign-off BEFORE `end_run`, and a job that is over or paused keeps its task row until the session has heard about it: `notice` holds a line until it is delivered; only a newer line, or him starting the job again, replaces it, so word every line to be true when it arrives late. Three runs without recorded progress raise one line, six pause the job. Waiting is not stalling.
- **`begin_run` decides inside its own transaction.** A pause or stop from another process just before it is kept; never check the state outside.
- **A lost task row pauses the job.** `row_gone` runs in the transaction that cancels or deactivates the row, also when the session goes away in the middle of a run. It never leaves a job that looks alive and is never woken.

This records decisions; it does not enforce them. A job runs with full access.

Tests: `app/engine/src/jobs/tests.rs`, `app/engine/src/jobs/store_tests.rs`, the `a_job_…` cases in `app/engine/src/tasks/wake.rs`. User doc: `docs/how-to/jobs.md`.

<a id="inv-110"></a>
### 110. A background run shows its group that it works, from the runtime and never from the model; showing it can neither fail nor hold up the run.

`app/engine/src/channels/phantomchat/working.rs`, called by `run_task_wake` in `app/engine/src/tasks/wake.rs`.

- **A guard, not two calls.** The dots end when the value `show` returned is dropped, so every way out of the turn ends them. It is dropped BEFORE the report is posted, or the dots would show under the finished answer.
- **One connection per relay for the whole run.** The stop goes out behind the last tick on the same connection. Do not send these through `OutboundRelayPool::cast`: it opens a connection per event, which over a run of an hour is thousands, and a late tick can overtake the stop.
- **Typing dots, not the activity bubble.** The app keeps one bubble per chat and does not name its phantom, so a background run would replace the bubble of a reply in progress.
- **Best effort.** Errors are dropped, a relay that fails is tried less and less often.
- **The report waits for one relay, never for all.** The end of the run breaks off a connection being made and an acknowledgement being waited for, then sends the stop. The first relay to confirm it releases the report; `STOP_WAIT` is the limit when none does. Do not settle for a written stop: a relay may drop an event it has not handled yet when the connection closes behind it.

Tests: `app/engine/src/channels/phantomchat/working/tests.rs`, `a_group_sees_the_phantom_work_until_its_report` in `app/engine/src/tasks/wake.rs`. User doc: `docs/how-to/phantomchat-activity.md`.
