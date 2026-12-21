/**
 * ============================================================================
 *  CHANNEL ABSTRACTION SEAM
 * ============================================================================
 *
 * This module defines the channel-agnostic interfaces the conversational
 * core (see `core/engine.ts`) talks to. It is the seam where NEW channels
 * (Matrix, and maybe Slack / Google Chat later) slot in WITHOUT any further
 * refactor of the engine.
 *
 * The contract, in one sentence:
 *
 *   The core only ever sees PLAINTEXT, channel-agnostic messages, and only
 *   ever speaks to a channel through the `Channel` adapter.
 *
 * --- The encryption seam (READ THIS BEFORE ADDING MATRIX) ---------------------
 *
 * A `Channel` exposes `encrypt(outbound)` / `decrypt(inbound)` hooks. These
 * are the ONLY place transport-level encryption ever happens:
 *
 *   - On ingest, the adapter calls `decrypt` so the engine receives plaintext.
 *   - On egress, the adapter calls `encrypt` so the wire carries ciphertext.
 *
 * Telegram bots have NO end-to-end encryption, so Telegram's `encrypt` /
 * `decrypt` are IDENTITY PASS-THROUGHS (see `telegram/channel.ts`). An
 * encrypted channel — e.g. Matrix with Megolm — would implement these so that
 * decrypt-on-ingest / encrypt-on-egress happens HERE, leaving the core
 * completely unaware that the conversation is encrypted on the wire.
 *
 * Do NOT add any crypto code to this repo today. This file defines the SHAPE
 * of the seam only; no algorithm, no key handling, no Matrix SDK.
 *
 * --- The inbound-loop seam ----------------------------------------------------
 *
 * `Channel.listen(signal)` is the channel-agnostic inbound-message loop shape:
 * an `AsyncIterable<ChannelMessage>` a future engine can `for await` over,
 * independent of whether the underlying transport long-polls (Telegram) or
 * holds a sync stream (Matrix). It is declared here as the future seam; the
 * Telegram engine currently still drives `transport.getUpdates(...)` directly
 * (see `core/engine.ts`) because wiring `listen()` in today would risk a
 * behaviour change in the long-poll / offset-advance logic. New channels
 * should implement `listen()`; adopting it in the engine is a separate, later
 * step.
 * ============================================================================
 */

/**
 * Normalized inbound message handed to the core, independent of channel.
 *
 * `TelegramMessage` (in `telegram/parse.ts`) EXTENDS this so existing code
 * keeps compiling unchanged. The core ids are channel-neutral STRINGS:
 * Telegram's numeric chat / user ids are stringified (`String(id)`) at the
 * adapter boundary (`telegram/parse.ts`) on ingest and parsed back to numbers
 * (`Number(id)`) at the adapter boundary (`telegram/transport.ts`) on egress.
 * Matrix / Slack / Google Chat ids are already strings, so they slot in here
 * with no further core change — which is the whole point of this seam.
 */
export interface ChannelMessage {
  /**
   * Conversation id — a channel-neutral STRING. For Telegram this is the
   * numeric chat id stringified at the adapter boundary; for other channels
   * it is whatever uniquely keys a conversation thread (already a string for
   * Matrix / Slack / Google Chat). Used to build the per-conversation memory
   * key (`telegram:<conversationId>`), to serialize turns per conversation,
   * and to route replies back.
   */
  conversationId: string;
  /**
   * The sender's stable user id within the channel, as a channel-neutral
   * STRING. Drives allow-listing / the trust perimeter. Telegram's numeric
   * user id is stringified at the adapter boundary.
   */
  senderId: string;
  /** Optional human-readable handle for the sender (logging, group labels). */
  fromUsername?: string;
  /**
   * The plaintext message body the core reasons over. For channels with
   * transport encryption this is the DECRYPTED text — the core never sees
   * ciphertext (see the encryption seam doc above).
   */
  text: string;
  /**
   * GROUP ROUTING (optional; currently only the phantomchat channel sets it).
   *
   * When the inbound message arrived as a GROUP message rather than a 1:1 DM,
   * this carries the group identifier the message belongs to. The phantomchat
   * channel surfaces it from the rumor's `['group', <id>]` tag and uses
   * `conversationId = "group:<groupId>"` so a group thread is keyed separately
   * from the sender's DM thread. Absent for plain DMs, so DM behaviour is
   * unchanged. The server uses its presence to decide whether to reply with a
   * group wrap (broadcast to all members) instead of a 1:1 DM wrap.
   */
  groupId?: string;
  /**
   * GROUP MEMBER LIST (optional; paired with `groupId`).
   *
   * The hex pubkeys carried in the inbound rumor's `['p', ...]` tags — i.e. the
   * group members the SENDER wrapped to (everyone except the sender themselves).
   * The bridge holds no group database, so this is the only source of truth for
   * who to broadcast a group reply back to. The server reconstructs the full
   * outbound member set from this list plus the sender (see server.ts).
   */
  groupMemberHexes?: string[];
  /**
   * GROUP NAME (optional; phantomchat only). Set on a group CONTROL message (a
   * create, add or rename in the app), which carries a name and nothing to
   * answer: no text, no member list, and the server runs no turn for it.
   * `at` is the event's own time (unix seconds).
   */
  groupName?: {
    name: string;
    at: number;
    /** Set only by a `group_create`, which states the class: a session (one
     *  principal and one phantom, retitled from its task) or a group. */
    kind?: "session" | "group";
  };
  /**
   * GROUP MEMBERSHIP CHANGE (optional; phantomchat only). Set on a LIVE group
   * control message that states who is in the group: `members` is the full
   * list a create or add carries, `removed` the member a remove names. Like
   * `groupName` it runs no turn; the server applies it to the team roster only
   * when the sender is a human principal (invariant 90), the same rule as a
   * principal's chat message. `at` is the control's own instant in unix
   * MILLISECONDS (`created_at` + the rumor's sub-second `ms` slot), so a
   * delayed control can be ordered against the changes already applied — and
   * against the message that started a turn, which usually shares its second.
   */
  groupMembership?: { members?: string[]; removed?: string; deleted?: boolean; at: number };
  /**
   * The group message's own instant in unix MILLISECONDS (`created_at` + the
   * rumor's sub-second `ms` slot), phantomchat groups only. Lets the team
   * roster order the member list a message carries against membership
   * controls, so a message delivered late cannot undo a removal, and a control
   * that landed while the message waited in a queue still counts as newer.
   */
  groupMembersAt?: number;
  /**
   * HISTORY (phantomchat groups only). True for a group message read back from
   * the relays' backlog (startup pull / pre-EOSE replay) rather than delivered
   * live. Context only: the server adds it to the group catch-up buffer and
   * never runs a turn, sends a receipt or updates routing for it.
   */
  history?: true;
  /**
   * CARD CAPABILITY (phantomchat only). True when the message's inner rumor
   * carried `["caps", "openui:1"]`: the sender's app can draw OpenUI cards.
   * Read by the card gate (src/channels/openui.ts); absent = cannot.
   */
  openuiCapable?: true;
  /**
   * ACTIVITY CAPABILITY (phantomchat only). True when the message's inner
   * rumor's `caps` tag listed `activity:1`: the sender's app draws the live
   * activity bubble (src/channels/phantomchat/activity.ts). Absent = cannot.
   */
  activityCapable?: true;
  /**
   * The message's own instant in unix MILLISECONDS (`created_at` + the rumor's
   * sub-second `ms` slot), phantomchat DMs only (groups carry
   * `groupMembersAt`). The card gate orders a person's messages by it, so a
   * message delivered late (relay lag, reconnect, P2P vs relay) cannot
   * overrule a newer one.
   */
  sentAt?: number;
  /**
   * CARD ACTION (phantomchat only). A card button press or form submit the
   * sender's app reported as the `[openui-action:<base64 json>]` last line of
   * the text (already removed from `text`). Same trust as the sender typing
   * `text`; see src/channels/openui.ts.
   */
  cardAction?: {
    kind: "button" | "form";
    action: string;
    label?: string;
    card?: string;
    values?: Record<string, string | boolean>;
  };
  /**
   * ORIGINATING MESSAGE ID (optional; currently only the phantomchat channel
   * sets it). The sender-side application message id the remote client uses to
   * track delivery — for phantomchat it is the DM envelope's `id` field, which
   * the PWA's DeliveryTracker keys on. The server uses it, AFTER the auth gate
   * admits the sender, to send a delivery receipt back (lighting the remote's
   * second tick and stopping its resend). Absent for channels with no
   * application-level delivery receipts (e.g. Telegram, which has its own).
   */
  messageId?: string;
  /**
   * STABLE EVENT ID (optional; phantomchat only). The NIP-17 rumor id of the
   * inbound message. The PhantomChat app names a message by this id when the
   * sender deletes it for everyone, so the server records it (with
   * `messageId`) in the inbound message ledger. See `deletion`.
   */
  rumorId?: string;
  /**
   * RUMOR IDS OF ABSORBED MESSAGES (optional; phantomchat only). When the
   * media-caption coalescer merges a held attachment into the caption that
   * follows it, the attachment's own rumor id lives on only here. The app
   * deletes by rumor id, so the ledger records these with the merged message.
   * Never receipted: delivery receipts use app ids (`alsoReceipt`).
   */
  absorbedRumorIds?: string[];
  /**
   * DELETE FOR EVERYONE (optional; phantomchat only). Set when the sender
   * deleted earlier messages of their own (the app's gift-wrapped
   * `delete-notification`). Carries no text and runs no turn: the server
   * redacts those messages from memory. Only the sender's own messages match.
   */
  deletion?: {
    messageIds: string[];
  };
  /**
   * VAULT SECRET (optional; phantomchat only). Set when the sender sent a
   * secret for the vault: the app's `vault-secret` envelope or a typed
   * `/secret NAME value`. `text` is then EMPTY, and the message never runs a
   * turn: the server stores the value in the persona vault and replies with
   * the name only. `value` is absent when the request is unusable (`problem`).
   * See channels/phantomchat/vaultSecret.ts.
   */
  vaultSecret?: {
    name: string;
    value?: string;
    problem?: "usage" | "group";
  };
  /**
   * INBOUND MEDIA (optional; currently only the phantomchat channel sets it).
   *
   * A voice note / attachment the sender wrapped as an AES-256-GCM encrypted
   * file stored on Blossom; the key/iv travel inside the gift-wrap envelope.
   * For a pure voice note `text` is empty and the turn driver (phantomchat
   * server) fetches+decrypts the file and transcribes it into the user message
   * before running the turn — mirroring the Telegram voice→STT path in
   * core/engine. Absent for plain text messages.
   */
  media?: {
    kind: "voice" | "image" | "video" | "file";
    url: string;
    sha256: string;
    keyHex: string;
    ivHex: string;
    mimeType: string;
    durationS?: number;
    /** Plaintext byte size from the envelope (used to skip oversized downloads). */
    size?: number;
    /**
     * Optional mirror URLs from the envelope (`servers` field). Receive falls
     * back across these (and hash GETs on the known Blossom list) when the
     * primary host is down. Absent on pre-#88 clients — primary URL still works.
     */
    servers?: string[];
  };
  /**
   * EMOJI REACTION (optional; currently only the phantomchat channel sets it).
   *
   * When present, this message is NOT a normal turn: it is an emoji reaction
   * the user placed on one of our earlier messages, and the server routes it to
   * the WAKE-BUT-SILENT reaction path (see core/reactions.ts) instead of a
   * standard reply turn. `text` is empty in this case — the reaction detail
   * lives here. Absent for every normal message, so the existing dispatch is
   * unchanged. (Telegram carries reactions on its own channel — via
   * `transport.getUpdates` — and never sets this field.)
   */
  reaction?: import("./reactions.ts").ChannelReaction;
}

/**
 * Channel-agnostic transport surface: the low-level send / receive / control
 * operations a channel exposes. `TelegramTransport` (in `telegram/transport.ts`)
 * EXTENDS this and narrows / adds Telegram-specific bits, so
 * `HttpTelegramTransport` still satisfies it.
 *
 * Methods every channel is expected to provide are required here; capabilities
 * that not all channels share (voice, attachments, command menus, identity
 * lookup) are optional on the base so a minimal transport can omit them, and
 * callers guard with `?.`. The Telegram extension re-declares the ones
 * Telegram always provides as required.
 *
 * The inbound loop is intentionally NOT on the transport — see `Channel.listen`.
 */
export interface ChannelTransport {
  /**
   * Send a plaintext text message to a conversation. `conversationId` is the
   * channel-neutral STRING id; a numeric-id transport (Telegram) converts at
   * its own boundary, never here.
   */
  sendMessage(conversationId: string, text: string): Promise<void>;
  /** Show a "typing" activity indicator (best-effort). */
  sendTyping(conversationId: string): Promise<void>;
  /** Send a voice clip. Optional: not every channel supports voice. */
  sendVoice?(conversationId: string, audio: Buffer, mime: string): Promise<void>;
  /** Show a "recording voice" activity indicator. Optional. */
  sendRecording?(conversationId: string): Promise<void>;
  /**
   * Commit / acknowledge the inbound offset (or equivalent watermark) so a
   * restart doesn't re-deliver already-handled messages. Optional: channels
   * without an offset model can omit it.
   */
  ackUpdates?(offset: number): Promise<void>;
  /** Download an attachment / file by channel-specific id. Optional. */
  downloadFile?(fileId: string): Promise<{ data: Buffer; mime: string }>;
  /** Fetch the bot's own identity (e.g. @username). Optional. */
  getMe?(): Promise<{ ok: true; username: string } | { ok: false }>;
  /** Register the bot's command menu with the platform. Optional. */
  setMyCommands?(
    commands: Array<{ command: string; description: string }>,
  ): Promise<void>;
}

/**
 * Static feature flags for a channel. Lets the core branch on what a channel
 * can actually do without sniffing for methods. Telegram is
 * `{ voice:true, typing:true, attachments:true, encryption:false }`; a Matrix
 * channel would set `encryption:true`.
 */
export interface ChannelCapabilities {
  /** Can synthesize + send voice clips. */
  voice: boolean;
  /** Can show typing / activity indicators. */
  typing: boolean;
  /** Can receive + download file attachments. */
  attachments: boolean;
  /**
   * Transport carries end-to-end encryption — i.e. `encrypt` / `decrypt` do
   * real work rather than passing through. Telegram bots: false.
   */
  encryption: boolean;
}

/**
 * An outbound message the core wants delivered, before any transport
 * encryption. The encrypt hook turns this into whatever the wire needs.
 */
export interface OutboundMessage {
  /** Channel-neutral STRING conversation id (see ChannelMessage). */
  conversationId: string;
  text: string;
}

/**
 * The adapter the core talks to. Bundles a transport, a parse step, a
 * `capabilities` flag set, and the encryption seam hooks.
 *
 * `T` is the concrete transport type (e.g. `TelegramTransport`) so the Telegram
 * adapter can expose its full surface without casts.
 */
export interface Channel<T extends ChannelTransport = ChannelTransport> {
  /** Channel identifier, e.g. "telegram", "matrix". */
  readonly id: string;
  /** Static feature flags — see ChannelCapabilities. */
  readonly capabilities: ChannelCapabilities;
  /** The low-level transport this channel drives. */
  readonly transport: T;

  /**
   * ENCRYPTION SEAM (egress). Given a plaintext outbound message from the
   * core, return what should actually be sent on the wire. Telegram: identity
   * pass-through. Matrix: Megolm-encrypt here. The core NEVER does this
   * itself — it only ever produces plaintext.
   */
  encrypt(outbound: OutboundMessage): OutboundMessage | Promise<OutboundMessage>;

  /**
   * ENCRYPTION SEAM (ingest). Given a freshly-received message, return it with
   * `text` as PLAINTEXT for the core. Telegram: identity pass-through. Matrix:
   * Megolm-decrypt here. The core only ever sees the output of this hook.
   */
  decrypt(inbound: ChannelMessage): ChannelMessage | Promise<ChannelMessage>;

  /**
   * INBOUND-LOOP SEAM. The channel-agnostic inbound stream: yield each
   * normalized (and decrypted) message until `signal` aborts. New channels
   * implement this. The Telegram engine does not yet consume it (see the
   * inbound-loop seam doc at the top of this file); it remains the documented
   * future seam.
   */
  listen?(signal?: AbortSignal): AsyncIterable<ChannelMessage>;
}
