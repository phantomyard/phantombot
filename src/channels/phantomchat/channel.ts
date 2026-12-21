/**
 * phantomchat `Channel` adapter.
 *
 * ===========================================================================
 *  ENCRYPTION SEAM — REAL CRYPTO (unlike Telegram's pass-throughs)
 * ===========================================================================
 * phantomchat is the first ENCRYPTED channel. Per the seam contract in
 * core/types.ts, ALL transport crypto happens at the adapter boundary so the
 * conversational core only ever sees PLAINTEXT:
 *
 *   - listen()  unwraps each inbound NIP-17 gift-wrap, VERIFIES it, parses the
 *               JSON envelope, and yields a plaintext ChannelMessage whose
 *               `senderId` is the cryptographically-proven sender hex pubkey
 *               (rumor.pubkey). The core never sees a gift-wrap.
 *   - encrypt() is the egress seam; for phantomchat the actual wrapping is done
 *               by the transport's sendMessage (it needs our secret key), so
 *               encrypt() stays an identity pass-through and the server calls
 *               transport.sendMessage with the recipient hex + plaintext.
 *
 * The auth allowlist is NOT applied here — listen() yields every verified
 * message and the SERVER (server.ts) gates on `senderId` against the allowlist
 * before running a turn. Keeping the gate in the server mirrors Telegram, whose
 * allowlist check also lives in the engine, not the adapter.
 * ===========================================================================
 */

import { extractCardAction, hasOpenUiCap } from "../openui.ts";
import { hasActivityCap } from "./activity.ts";
import { log } from "../../lib/logger.ts";
import { isVoiceModelsRumor, type VoiceModelsHandler } from "./voiceModels.ts";
import { isLocalToolsRumor } from "./localTools.ts";
import { isGroupRequestRumor } from "./groupRequests.ts";
import {
  parseSecretCommand,
  parseSecretEnvelope,
  SECRET_ENVELOPE_TYPE,
} from "./vaultSecret.ts";
import type {
  Channel,
  ChannelCapabilities,
  ChannelMessage,
  OutboundMessage,
} from "../core/types.ts";
import type { ChannelReaction } from "../core/reactions.ts";
import {
  GiftWrapVerificationError,
  unwrapNip17Message,
  unwrapV2,
  isV2Event,
  getMsSlotFromTags,
  type NTNostrEvent,
} from "../../lib/nostrCrypto.ts";
import type { PhantomchatTransport } from "./transport.ts";

/**
 * phantomchat's static capabilities. Nostr DMs carry text + a typing indicator
 * (a NIP-16 ephemeral kind-20001 event — see transport.sendTyping). Voice is
 * now supported on 1:1 DMs and groups: the bot synthesizes a reply (TTS),
 * AES-256-GCM encrypts it, uploads to Blossom, and gift-wraps a `type:"voice"`
 * envelope (see transport.sendVoice and sendGroupVoice). Inbound voice notes are transcribed (STT) in
 * server.ts. Attachments beyond voice are not sent. DMs ARE end-to-end
 * encrypted (NIP-17 gift-wrap), so `encryption: true`.
 */
export const PHANTOMCHAT_CAPABILITIES: ChannelCapabilities = {
  voice: true,
  typing: true,
  attachments: false,
  encryption: true,
};

/**
 * How often the self-heal watchdog polls relay connection health. A dropped
 * relay's inbound subscription is dead until the next check, so this bounds the
 * worst-case deaf window after a hard relay drop. 20s balances quick recovery
 * against not thrashing re-subscriptions on a transient blip (enablePing's ~30s
 * keepalive means most idle drops never happen in the first place).
 */
export const SUBSCRIPTION_HEAL_CHECK_MS = 20_000;

/**
 * How often the catch-up poll re-queries the relays for recent gift-wraps. This
 * is the delivery backbone: relays sometimes silently fail to PUSH a freshly-
 * published wrap to an already-live subscription (the proven cause of the "first
 * message ghosts" bug), but the wrap still PERSISTS on the relay. Every tick we
 * pull the last `BACKFILL_POLL_WINDOW_SEC` of wraps and run them through the same
 * dedup'd onWrap, so any missed message self-heals within one interval. We no
 * longer depend on the live push for correctness — only for latency.
 */
export const BACKFILL_POLL_MS = 15_000;

/**
 * How far back (seconds) each catch-up poll reaches. Must comfortably exceed the
 * poll interval so consecutive windows overlap and nothing can fall between two
 * polls. Dedup makes the overlap free.
 */
export const BACKFILL_POLL_WINDOW_SEC = 90;

/**
 * How far back (seconds) the one-off startup GROUP HISTORY pull reaches. After
 * a restart the server's in-memory group catch-up buffer is empty, so we
 * re-read our own encrypted copies of recent group messages from the relays
 * (the same store the app rebuilds its bubble pane from) and hand them over as
 * history: context only, never a turn. The buffer keeps only the newest
 * GROUP_BUFFER_MAX per group, so a wide window costs a few decrypts, nothing more.
 */
export const GROUP_HISTORY_WINDOW_SEC = 48 * 3600;

// Envelope `type` values that carry a Blossom file rather than plain text
// (see chat-api.sendFileMessage / GroupAPI.sendFile in the PWA). Matches the
// PWA's ChatMessageType media kinds.
const MEDIA_ENVELOPE_TYPES = new Set(["voice", "image", "video", "gif", "file"]);

/**
 * The application-level message envelope carried INSIDE a rumor's `content`,
 * as a JSON string. This is the wire contract with the PWA: the rumor content
 * is NOT the raw text but this object stringified.
 *
 * IMPORTANT compatibility notes (must match the PWA exactly):
 *   - `from` / `to` are 64-char HEX pubkeys (NOT npub).
 *   - `timestamp` is in MILLISECONDS (Date.now()), not Nostr seconds.
 *   - We only handle `type === "text"`; any other type is ignored silently.
 *
 * Security: `from` is attacker-controllable (it's just a field in the
 * plaintext), so it is used ONLY for building the reply destination echo and
 * NEVER for auth. Auth keys off the cryptographic `rumor.pubkey` instead.
 */
export interface PhantomchatEnvelope {
  id: string;
  from: string;
  to: string;
  type: string;
  content: string;
  timestamp: number;
}

/**
 * A secondary inbound source for gift-wraps that arrive over a NON-relay
 * transport (the P2P WebRTC data channel). `listen()` registers its `onWrap`
 * here while running and clears it on abort, so a directly-received wrap flows
 * through the EXACT same ingest (unwrap → verify → dedup → live-gate → turn) as
 * a relay-delivered one. The relay stays the delivery floor; this is a faster,
 * redundant path. Implemented by `p2p/channelBridge.ts`; absent (and inert) when
 * P2P is disabled. Kept as a local interface so the channel takes no dependency
 * on the p2p layer.
 */
export interface InboundWrapSink {
  setSink(handler: ((event: NTNostrEvent) => void) | null): void;
}

export interface PhantomchatChannelInput {
  /** Our secret key — used to unwrap inbound gift-wraps. */
  secretKey: Uint8Array;
  /** Our 64-char hex pubkey — the `#p` value we subscribe for. */
  publicKeyHex: string;
  /** The relay-pool transport (subscribe + publish). */
  transport: PhantomchatTransport;
  /**
   * Optional non-relay inbound source (P2P WebRTC). When present, `listen()`
   * registers its `onWrap` so directly-received gift-wraps are ingested through
   * the same path as relay ones. Omit to run relay-only (the default).
   */
  inboundSink?: InboundWrapSink;
  voiceModels?: VoiceModelsHandler;
  /**
   * Self-heal watchdog poll interval (ms). Defaults to
   * `SUBSCRIPTION_HEAL_CHECK_MS`; overridable so tests can drive the watchdog
   * without a 20s wait.
   */
  healCheckMs?: number;
  /**
   * Catch-up poll interval (ms). Defaults to `BACKFILL_POLL_MS`; overridable so
   * tests can drive the poll without a 15s wait.
   */
  backfillPollMs?: number;
  /**
   * Startup group-history pull window (seconds). When > 0, `listen()` first
   * pulls the last N seconds of wraps addressed to us and yields the GROUP
   * messages among them with `history: true` (context only, never a turn).
   * Production passes GROUP_HISTORY_WINDOW_SEC; omitted / 0 = off.
   */
  groupHistoryWindowSec?: number;
}

/** Control messages that state a group's current name. */
const NAMING_CONTROLS: ReadonlySet<unknown> = new Set([
  "group_create",
  "group_add_member",
  "group_info_update",
]);

/** The name a group control rumor states, if it states one for its own group. */
function groupNameFromControl(
  rumor: { content: string; tags: string[][] },
): { groupId: string; name: string; kind?: "session" | "group" } | undefined {
  const groupId = rumor.tags.find((t) => t[0] === "group")?.[1];
  try {
    const p = JSON.parse(rumor.content);
    if (
      groupId && p && typeof p === "object" && NAMING_CONTROLS.has(p.type) &&
      p.groupId === groupId && typeof p.groupName === "string" && p.groupName.trim()
    ) {
      // Only a create states the class (`groupKind` is absent for a group).
      const kind = p.type === "group_create" ? (p.groupKind === "session" ? "session" : "group") : undefined;
      return { groupId, name: p.groupName, ...(kind ? { kind } : {}) };
    }
  } catch {
    // malformed: dropped with every other control message
  }
  return undefined;
}

const HEX64 = /^[0-9a-f]{64}$/;

/**
 * A rumor's own instant in MILLISECONDS: its `created_at` plus the sub-second
 * slot of its `ms` tag (see MS_TAG in lib/nostrCrypto). Roster ordering needs
 * it (issue #830): a membership control and the message that started the turn
 * usually share a `created_at` SECOND, and a tie there decides whether a newly
 * added member gets the reply. An untagged legacy rumor falls back to the top
 * of its second, so it never wins a tie against a tagged one.
 */
function rumorInstant(rumor: { created_at: number; tags: string[][] }): number {
  return rumor.created_at * 1000 + (getMsSlotFromTags(rumor.tags) ?? 0);
}

/**
 * Who a group control rumor says is in its own group: the full member list a
 * create or add carries, the one member a remove names, or that the group was
 * deleted for everyone (`group_delete`, sent by the admin on an admin delete).
 * Whether the sender may define the roster or end the group is the server's
 * call (only a human principal may).
 */
function groupMembershipFromControl(
  rumor: { content: string; tags: string[][] },
): { members?: string[]; removed?: string; deleted?: boolean } | undefined {
  const groupId = rumor.tags.find((t) => t[0] === "group")?.[1];
  try {
    const p = JSON.parse(rumor.content);
    if (!groupId || !p || typeof p !== "object" || p.groupId !== groupId) return undefined;
    if (p.type === "group_create" || p.type === "group_add_member") {
      if (!Array.isArray(p.memberPubkeys)) return undefined;
      const members = p.memberPubkeys
        .filter((h: unknown): h is string => typeof h === "string")
        .map((h: string) => h.toLowerCase())
        .filter((h: string) => HEX64.test(h));
      return members.length > 0 ? { members: [...new Set<string>(members)] } : undefined;
    }
    if (p.type === "group_remove_member" && typeof p.targetPubkey === "string") {
      const removed = p.targetPubkey.toLowerCase();
      return HEX64.test(removed) ? { removed } : undefined;
    }
    // The admin deleted the group for everyone. There is no member list to
    // apply — the group itself is gone, so a group-bound task must stop.
    if (p.type === "group_delete") {
      return { deleted: true };
    }
  } catch {
    // malformed: dropped with every other control message
  }
  return undefined;
}

/**
 * SERIALIZED INGEST. Transport callbacks (`subscribeMany`'s `onevent`) cannot be
 * awaited, so an async handler handed to them directly lets two events race:
 * whichever finishes first reaches the consumer first, regardless of arrival
 * order. Chain the calls instead, so a consumer that depends on order (a
 * conversation's turn sequence, an attachment and the text that captions it)
 * sees ARRIVAL order. A rejected call is reported and the chain continues —
 * one bad wrap must not wedge every message behind it.
 */
export function createSerializedIngest<T>(
  work: (arg: T) => Promise<void>,
  onError: (e: unknown) => void,
  timeoutMs: number = INGEST_UNIT_TIMEOUT_MS,
): (arg: T) => void {
  let chain: Promise<void> = Promise.resolve();
  // A HANGING unit (#737) is worse than a rejected one: the chain is global to
  // the listener, so a wrap that never settles would silence every peer, with
  // nothing logged. Race each unit against a timer and report a timeout through
  // the same onError, so a stuck wrap fails like a rejected one and the chain
  // moves on. The stuck work is not cancellable; if it settles later its result
  // is simply out of order, which beats a deaf bot.
  const bounded = (arg: T): Promise<void> => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<void>((_, reject) => {
      timer = setTimeout(
        () => reject(new Error(`ingest unit timed out after ${timeoutMs}ms`)),
        timeoutMs,
      );
    });
    return Promise.race([work(arg), timeout]).finally(() => clearTimeout(timer));
  };
  return (arg: T): void => {
    chain = chain.then(() => bounded(arg)).catch(onError);
  };
}

/** Upper bound on one serialized ingest unit (one wrap's unwrap + parse). */
export const INGEST_UNIT_TIMEOUT_MS = 30_000;

/**
 * Build the phantomchat `Channel`. `listen()` drives the inbound loop:
 * subscribe → unwrap+verify → parse envelope → yield plaintext ChannelMessage.
 *
 * Dedup is two-layered, matching the spec: relays re-deliver the same wrap, and
 * a single logical message also arrives as two wraps (recipient + self) — we
 * skip our OWN self-wraps (sender hex === our hex) and dedup by wrap event id
 * AND by rumor id so neither relay re-delivery nor the self-wrap echo produces
 * a duplicate turn.
 */
export function createPhantomchatChannel(
  input: PhantomchatChannelInput,
): Channel<PhantomchatTransport> {
  const { secretKey, publicKeyHex, transport } = input;
  const healCheckMs = input.healCheckMs ?? SUBSCRIPTION_HEAL_CHECK_MS;
  const backfillPollMs = input.backfillPollMs ?? BACKFILL_POLL_MS;
  const groupHistoryWindowSec = input.groupHistoryWindowSec ?? 0;

  return {
    id: "phantomchat",
    capabilities: PHANTOMCHAT_CAPABILITIES,
    transport,

    // ENCRYPTION SEAM (egress) — identity. The real wrapping needs our secret
    // key and happens in transport.sendMessage; the server hands plaintext +
    // recipient hex straight to that. Keeping this an identity pass-through
    // satisfies the Channel contract without duplicating the wrap path.
    encrypt(outbound: OutboundMessage): OutboundMessage {
      return outbound;
    },

    // ENCRYPTION SEAM (ingest) — identity at this hook because listen() already
    // produces fully-decrypted plaintext ChannelMessages (the unwrap happens
    // there, where it can also verify + drop forgeries). Present for contract
    // symmetry with the seam doc.
    decrypt(inbound: ChannelMessage): ChannelMessage {
      return inbound;
    },

    async *listen(signal?: AbortSignal): AsyncIterable<ChannelMessage> {
      // Bridge the callback-style relay subscription into an async iterator.
      // Inbound wraps land in `queue`; the generator drains it, parking on a
      // promise when empty and resuming when a wrap (or abort) wakes it.
      const queue: ChannelMessage[] = [];
      let wake: (() => void) | undefined;
      let closed = false;

      // Dedup state. Relays re-deliver; one message = two wraps (recipient +
      // self). Bound both sets so a long-lived listener can't grow unbounded.
      const seenWrapIds = new Set<string>();
      const seenRumorIds = new Set<string>();
      // Reaction dedup + removal correlation. `seenReactionIds` dedups relay
      // re-delivery of the same kind-7/kind-5 event. `reactionById` remembers a
      // kind-7 reaction's {conversationId, emoji} keyed by its event id, so when
      // a later kind-5 deletes that id we know which emoji left and in which
      // thread (a NIP-09 delete names only the reaction event id, not the emoji).
      const seenReactionIds = new Set<string>();
      const reactionById = new Map<string, { conversationId: string; emoji: string }>();
      const remember = (set: Set<string>, id: string): boolean => {
        if (set.has(id)) return false;
        set.add(id);
        // Cheap cap: drop the oldest insertion when we cross the bound. Sets
        // iterate in insertion order, so the first key is the oldest.
        if (set.size > 5000) {
          const oldest = set.values().next().value;
          if (oldest !== undefined) set.delete(oldest);
        }
        return true;
      };

      const onWrap = async (
        event: NTNostrEvent,
        liveAtArrival: boolean,
      ): Promise<void> => {
        // Emoji reactions (kind 7/5) ride this same `#p` subscription but are
        // plaintext, not gift-wraps — dispatch them and return before the
        // unwrap path (which would try to decrypt a non-wrap and drop it).
        if (event.kind === 7 || event.kind === 5) {
          handleReaction(event, liveAtArrival);
          return;
        }
        // (1) Dedup by wrap event id — relays re-deliver the identical wrap.
        if (!remember(seenWrapIds, event.id)) return;

        let rumor: Awaited<ReturnType<typeof unwrapNip17Message>>;
        try {
          // Verifying unwrap. V2 events use AES-GCM with shared symmetric key;
          // legacy events use NIP-17 gift-wrap. Both verify sender identity.
          if (isV2Event(event)) {
            rumor = await unwrapV2(event, secretKey);
          } else {
            rumor = unwrapNip17Message(event, secretKey);
          }
        } catch (e) {
          if (e instanceof GiftWrapVerificationError) {
            log.debug("phantomchat: dropping unverifiable gift-wrap", {
              code: e.code,
            });
          } else {
            log.debug("phantomchat: gift-wrap unwrap failed", {
              error: (e as Error).message,
            });
          }
          return;
        }

        // (3) Skip our OWN self-wrap. wrapNip17Message publishes a self-copy
        // for multi-device recovery; on the bot that self-copy would otherwise
        // look like an inbound message from ourselves. The sender is the
        // cryptographic rumor.pubkey.
        // EXCEPTION: a non-live GROUP self-copy is kept as a history marker
        // (it tells the server which buffered messages we already answered).
        const senderHex = rumor.pubkey.toLowerCase();
        const fromSelf = senderHex === publicKeyHex.toLowerCase();
        const isGroupRumor = rumor.tags.some(
          (t) => t[0] === "group" && typeof t[1] === "string" && t[1].length > 0,
        );
        if (fromSelf && (liveAtArrival || !isGroupRumor)) return;

        // (4) Dedup by rumor id — the SAME logical message can arrive via more
        // than one wrap; the rumor id is stable across them.
        if (!remember(seenRumorIds, rumor.id)) return;

        if (isVoiceModelsRumor(rumor)) {
          if (rumor.tags.some(tag => tag[0] === "group")) return;
          input.voiceModels?.(rumor);
          return;
        }

        // Local PC tools control traffic (#747) is read by `phantombot device`,
        // never by the turn pipeline. Dropped on the TAGS, before any parse, so
        // a malformed body can't fall through to the plain-text path.
        if (isLocalToolsRumor(rumor)) return;

        // Answers to `phantombot group` requests (groupRequests.ts) are read by
        // that command's own short-lived session, never by the turn pipeline.
        if (isGroupRequestRumor(rumor)) return;

        // Group CONTROL traffic (create, add, remove, delete, rename, edit, ...)
        // is never a message. The name, membership and deletion are read from
        // it; whether the sender may state them is the server's call. Dropped on the TAG,
        // and its p-tag is only the recipient, so it must never be taken for a
        // member list.
        if (isGroupRumor && rumor.tags.some((t) => t[0] === "control")) {
          const groupId = rumor.tags.find((t) => t[0] === "group")?.[1] ?? "";
          const named = fromSelf ? undefined : groupNameFromControl(rumor);
          // Membership only when LIVE: after a restart the roster is rebuilt
          // from the principal's messages anyway. Live is not the same as NEW
          // (a delayed or reconnect-backlog control can still arrive after a
          // newer one), so the control's own time rides along and the server
          // orders it against what it already applied.
          const parsed =
            fromSelf || !liveAtArrival ? undefined : groupMembershipFromControl(rumor);
          const membership = parsed ? { ...parsed, at: rumorInstant(rumor) } : undefined;
          if (named || membership) {
            queue.push({
              conversationId: `group:${groupId}`,
              senderId: senderHex,
              text: "",
              groupId,
              ...(named
                ? { groupName: { name: named.name, at: rumor.created_at, ...(named.kind ? { kind: named.kind } : {}) } }
                : {}),
              ...(membership ? { groupMembership: membership } : {}),
            });
            wake?.();
          }
          return;
        }

        // (5) Parse the JSON envelope. `type === "text"` is a chat message;
        // `presence-ping` / `presence-pong` are legacy types, silently dropped
        // (presence was removed — see drop below); any other type (or malformed
        // JSON) is ignored silently.
        // NIP-17 dual-read. Two accepted shapes:
        //   - Legacy PhantomChat JSON envelope {type, content, id, nonce}.
        //   - Standard NIP-17: rumor.content IS the plain message text (what
        //     0xchat/Amethyst and the aligned PWA send). Resolved below.
        let parsedContent: any = null;
        try {
          const p = JSON.parse(rumor.content);
          if (p && typeof p === "object") parsedContent = p;
        } catch {
          // not JSON → standard NIP-17 plain-text message (handled below)
        }
        // Only OUR text envelope has a string `type`. A plain-text body that
        // happens to be JSON without a `type` falls through to the plain-text path.
        const envelope: {id?: unknown; type?: unknown; content?: unknown; nonce?: unknown; fileMetadata?: unknown} | null =
          parsedContent && typeof parsedContent.type === "string" ? parsedContent : null;

        // Media envelope. The PWA wraps media in the SAME typed envelope as
        // text, with `type` = the media kind (voice/image/video/gif/file). Two
        // wire shapes (see chat-api.sendFileMessage and GroupAPI.sendFile):
        //   - DM:    envelope.content is a JSON STRING of the file metadata
        //            ({url, sha256, key, iv, mediaType, duration, ...}).
        //   - Group: envelope.fileMetadata is the metadata OBJECT
        //            ({url, sha256, keyHex, ivHex, ...}); envelope.content is
        //            the caption.
        // Detect it BEFORE the `type !== "text"` reject below, else real voice
        // notes / attachments are dropped. Accept both key/iv and keyHex/ivHex.
        let media: ChannelMessage["media"] | undefined;
        let mediaCaption = "";
        if (envelope && MEDIA_ENVELOPE_TYPES.has(envelope.type as string)) {
          let fm: any = null;
          if (envelope.fileMetadata && typeof envelope.fileMetadata === "object") {
            fm = envelope.fileMetadata; // group
            if (typeof envelope.content === "string") mediaCaption = envelope.content;
          } else if (typeof envelope.content === "string") {
            try {
              fm = JSON.parse(envelope.content); // DM (content is the metadata JSON string)
            } catch {
              fm = null;
            }
            if (fm && typeof fm.caption === "string") mediaCaption = fm.caption;
          }
          if (fm && typeof fm.url === "string" && typeof fm.sha256 === "string") {
            const keyHex =
              typeof fm.keyHex === "string" ? fm.keyHex : typeof fm.key === "string" ? fm.key : "";
            const ivHex =
              typeof fm.ivHex === "string" ? fm.ivHex : typeof fm.iv === "string" ? fm.iv : "";
            if (keyHex && ivHex) {
              const mt = typeof fm.mediaType === "string" ? fm.mediaType : (envelope.type as string);
              // Optional multi-mirror list (phantomchat #88). Accept either
              // `servers` (canonical) or `mirrors` (older draft). Sender-
              // controlled, so https-only + hard cap of 8 (bound fan-out).
              const rawServers = Array.isArray(fm.servers)
                ? fm.servers
                : Array.isArray(fm.mirrors)
                  ? fm.mirrors
                  : undefined;
              const servers = rawServers
                ?.filter(
                  (u: unknown): u is string =>
                    typeof u === "string" && u.startsWith("https://"),
                )
                .map((u: string) => u.replace(/\/+$/, ""))
                .slice(0, 8);
              media = {
                kind: mt === "voice" || mt === "image" || mt === "video" ? mt : "file",
                url: fm.url,
                sha256: fm.sha256,
                keyHex,
                ivHex,
                mimeType: typeof fm.mimeType === "string" ? fm.mimeType : "application/octet-stream",
                durationS: typeof fm.duration === "number" ? fm.duration : undefined,
                size: typeof fm.size === "number" ? fm.size : undefined,
                ...(servers && servers.length > 0 ? { servers } : {}),
              };
            }
          }
        }

        // (5b) DELETE FOR EVERYONE. The PhantomChat app's "Also delete for
        // <peer>" sends a gift-wrapped {type:"delete-notification", eventIds}
        // naming the sender's OWN deleted messages by rumor id (chat-api
        // publishMessageDeletions). Surfaced as a text-less ChannelMessage so
        // the server can redact those messages from memory; it never runs a
        // turn. Accepted from backlog too (BEFORE the live-gate): the bot may
        // have been offline when the sender deleted, and a redaction is
        // idempotent. The sender is the cryptographic rumor.pubkey, and the
        // server's ledger only matches that sender's messages.
        if (envelope?.type === "delete-notification") {
          const raw = (parsedContent as { eventIds?: unknown }).eventIds;
          const messageIds = Array.isArray(raw)
            ? raw
                .filter((v): v is string => typeof v === "string" && v.length > 0 && v.length <= 256)
                .slice(0, 200)
            : [];
          if (messageIds.length > 0 && !fromSelf) {
            queue.push({
              conversationId: senderHex,
              senderId: senderHex,
              text: "",
              deletion: { messageIds },
            });
            wake?.();
          }
          return;
        }

        // (6) LIVE-GATE. On (re)connect the relays replay up to 49h of stored
        // gift-wraps (the wide `since` we need so live backdated wraps aren't
        // filtered — see transport.subscribeGiftWraps). We must NOT act on that
        // history: a restart would otherwise re-reply to every past DM, and a
        // stale ping's pong is useless (the sender long ago timed that nonce
        // out). So we act only once a message arrives LIVE, i.e. after the
        // relays have signalled EOSE. Everything before EOSE is already marked
        // seen above (wrap id + rumor id), so it's silently consumed — never
        // enqueued, never re-ponged, never reprocessed if re-delivered.
        //
        // The flag is the one captured at ARRIVAL, not read now: this function
        // runs when its turn in the ingest chain comes up, so a wrap delivered
        // before EOSE can still be queued when EOSE fires. Reading `live` here
        // would admit that backlog as if it had arrived live.
        //
        // GROUP backlog is the one exception: it is yielded as HISTORY (see
        // step 8), which the server only buffers as catch-up context. A history
        // message never runs a turn, sends a receipt or touches routing.
        if (!liveAtArrival && !isGroupRumor) {
          log.debug("phantomchat: skipping backlog gift-wrap (pre-EOSE)");
          return;
        }

        // (7) PRESENCE was removed (the client no longer shows online/last-seen
        // and no longer pings). Drop any stale presence envelope silently — never
        // pong, never enqueue a turn.
        if (envelope?.type === "presence-ping" || envelope?.type === "presence-pong") {
          return;
        }

        // (7a) VAULT SECRET. The app's `vault-secret` envelope, or a typed
        // `/secret NAME value` line, goes to the vault and NEVER becomes a
        // turn: the value is taken off here, before the coalescer, the card
        // parser or the turn path can see it, and the message carries empty
        // text. Live only (the gate above): a replayed old secret must not
        // overwrite a newer value, and a group backlog secret must not reach
        // the catch-up buffer. A secret in a group already reached every
        // member, so its value is dropped here and the server refuses it.
        // Media captions are not checked (a caption is not a secret path).
        if (!media && !fromSelf) {
          const secret =
            envelope?.type === SECRET_ENVELOPE_TYPE
              ? parseSecretEnvelope(envelope.content)
              : envelope
                ? envelope.type === "text" && typeof envelope.content === "string"
                  ? parseSecretCommand(envelope.content)
                  : undefined
                : typeof rumor.content === "string"
                  ? parseSecretCommand(rumor.content)
                  : undefined;
          if (secret) {
            // Group backlog is replayed as catch-up context: a secret must
            // never reach that buffer, and an old one is not answered again.
            if (!liveAtArrival) return;
            const secretGroup = rumor.tags.find(
              (t) => t[0] === "group" && typeof t[1] === "string" && t[1].length > 0,
            )?.[1];
            // The app's delivery tracker keys every send by the RUMOR id
            // (envelope sends included), so that is the id to receipt.
            const secretMessageId = rumor.id;
            queue.push({
              conversationId: secretGroup ? `group:${secretGroup}` : senderHex,
              senderId: senderHex,
              text: "",
              messageId: secretMessageId,
              ...(secretGroup
                ? {
                    groupId: secretGroup,
                    groupMemberHexes: rumor.tags
                      .filter((t) => t[0] === "p" && typeof t[1] === "string")
                      .map((t) => t[1]!.toLowerCase()),
                    vaultSecret: { name: secret.name, problem: "group" as const },
                  }
                : { vaultSecret: secret }),
            });
            wake?.();
            return;
          }
        }

        // Resolve the message text + id from whichever shape arrived.
        let text: string;
        let messageId: string | undefined;
        if (media) {
          // Media: the body text is the caption (empty for a bare voice note);
          // the server fetches+decrypts (and, for voice, transcribes) before the
          // turn. Receipt off the envelope's app id (what the PWA's file
          // delivery tracker keys on), falling back to the rumor id.
          text = mediaCaption;
          messageId =
            typeof envelope!.id === "string" && envelope!.id ? (envelope!.id as string) : rumor.id;
        } else if (envelope) {
          // Legacy envelope: only `text` envelopes become turns (reactions/etc. drop).
          if (envelope.type !== "text" || typeof envelope.content !== "string") {
            return;
          }
          text = envelope.content;
          if (typeof envelope.id === "string" && envelope.id) messageId = envelope.id;
        } else {
          // Standard NIP-17 plain-text DM. Empty bodies (e.g. delivery-receipt
          // rumors carry empty content) are ignored so we never run an empty turn.
          if (typeof rumor.content !== "string" || !rumor.content.trim()) {
            return;
          }
          text = rumor.content;
          messageId = rumor.id; // NIP-17 keys receipts/edits off the rumor id
        }

        // (8) GROUP ROUTING. The PWA wraps a GROUP message with the same text
        // envelope content as a DM, distinguishing it ONLY in the rumor tags: a
        // `['group', <groupId>]` tag plus one `['p', <memberHex>]` tag per OTHER
        // member (see the PWA's wrapGroupMessage). Without reading those tags
        // every group message looks like a DM and the reply goes back 1:1 to
        // the sender instead of into the group — the HQ bug. So: if a group tag
        // is present, thread the turn under a `group:<groupId>` conversation and
        // carry the member hexes so the server can broadcast the reply to the
        // whole group. No group DB is needed: the member list rides inbound.
        // (7b) CARDS: can the sender's app draw OpenUI cards, and is this a
        // card button/form action? Both ride as tags on the encrypted rumor
        // (see src/channels/openui.ts); a malformed action tag is dropped, the text stays.
        const extracted = extractCardAction(text);
        text = extracted.text;
        const cardAction = extracted.action;
        const cardFields = {
          ...(hasOpenUiCap(rumor.tags) ? { openuiCapable: true as const } : {}),
          ...(hasActivityCap(rumor.tags) ? { activityCapable: true as const } : {}),
          ...(cardAction ? { cardAction } : {}),
        };

        const groupTag = rumor.tags.find(
          (t) => t[0] === "group" && typeof t[1] === "string" && t[1].length > 0,
        );
        const groupId = groupTag?.[1];

        if (groupId) {
          // Members the sender wrapped to (everyone but the sender). Lowercased
          // for stable comparison; the sender adds itself back on reply.
          const memberHexes = rumor.tags
            .filter((t) => t[0] === "p" && typeof t[1] === "string")
            .map((t) => t[1]!.toLowerCase());
          queue.push({
            ...cardFields,
            // Key the thread by the group, not the peer, so a group and a 1:1
            // DM with the same person stay distinct conversations.
            conversationId: `group:${groupId}`,
            // senderId stays the proven sender hex — the auth gate is per-person
            // regardless of whether the message came via a group.
            senderId: senderHex,
            text,
            groupId,
            groupMemberHexes: memberHexes,
            groupMembersAt: rumorInstant(rumor),
            ...(messageId ? { messageId } : {}),
            rumorId: rumor.id,
            ...(media ? { media } : {}),
            ...(liveAtArrival ? {} : { history: true }),
          });
          wake?.();
          return;
        }

        // Yield a plaintext, channel-neutral message. conversationId and
        // senderId are BOTH the proven sender hex: a DM thread is keyed by the
        // peer, and the trust perimeter gates on this same proven id.
        //
        // messageId carries the envelope's app message id so the SERVER can send
        // a delivery receipt back AFTER the auth gate admits the sender — we do
        // NOT receipt here, or we'd ack (and de-stealth) non-allowlisted
        // strangers the gate is meant to drop silently.
        queue.push({
          ...cardFields,
          sentAt: rumorInstant(rumor),
          conversationId: senderHex,
          senderId: senderHex,
          text,
          ...(messageId ? { messageId } : {}),
          rumorId: rumor.id,
          ...(media ? { media } : {}),
        });
        wake?.();
      };

      // SERIALIZED INGEST. onWrap can await (a v2 wrap goes through the async
      // unwrapV2), and a nostr subscription callback cannot be awaited — so
      // handing `onWrap` straight to the transport lets two wraps race and land
      // in `queue` in whatever order they finished decrypting. That silently
      // reorders a conversation: two quick replies can swap, and a caption can
      // overtake the attachment it belongs to (the server coalesces a bare
      // attachment with the text that follows it). Chain the calls instead so
      // the queue sees ARRIVAL order — the order the sender's client published.
      type IngestUnit =
        | { event: NTNostrEvent; live: boolean }
        | { run: () => Promise<void> };
      const ingest = createSerializedIngest(
        (unit: IngestUnit) =>
          "run" in unit ? unit.run() : onWrap(unit.event, unit.live),
        (e: unknown) => {
          log.warn("phantomchat: inbound wrap failed", {
            error: (e as Error).message,
          });
        },
      );

      const historyIngest = (run: () => Promise<void>): void => ingest({ run });

      // The live-gate flag (see onWrap step 6). Flipped true on EOSE — or after
      // a fallback timeout, in case a slow/dead relay never sends EOSE and would
      // otherwise wedge the bot in "backlog mode" forever (deaf to new DMs).
      let live = false;
      const goLive = (): void => {
        if (!live) {
          live = true;
          log.info("phantomchat: backlog drained — now live");
        }
      };
      const liveFallback = setTimeout(goLive, 8000);

      // ARRIVAL-TIME LIVE SNAPSHOT. Every transport callback (relay push, P2P
      // sink, catch-up poll) enters here, so `live` is read synchronously in the
      // frame that delivered the event and handed to the chained work. Reading
      // it later, inside onWrap, would classify a pre-EOSE wrap as live whenever
      // EOSE fired while it was still queued — the restart-replays-49h-of-DMs
      // failure the gate exists to prevent.
      const deliver = (event: NTNostrEvent): void => {
        ingest({ event, live });
      };

      // STARTUP GROUP HISTORY. Queued on the ingest chain BEFORE the live
      // subscription exists, so every live wrap is processed after the history
      // and the server's buffer is refilled before the first post-restart turn.
      // Only wraps older than the catch-up poll's window count as history:
      // anything newer is left unseen for the live subscription AND the poll,
      // so a message the relay stored but never pushed is still answered by
      // the poll instead of being swallowed as context. Relies on truthful wrap
      // timestamps (nostrCrypto: no backdating). Best-effort: a slow/failed
      // pull just means an emptier buffer (fetchGiftWrapsSince has its own
      // short timeout).
      if (groupHistoryWindowSec > 0) {
        const startedSec = Math.floor(Date.now() / 1000);
        historyIngest(async () => {
          let events: NTNostrEvent[];
          try {
            events = await transport.fetchGiftWrapsSince(
              publicKeyHex,
              startedSec - groupHistoryWindowSec,
            );
          } catch (e) {
            log.debug("phantomchat: group history pull failed", {
              error: (e as Error).message,
            });
            return;
          }
          const historyCutoff = startedSec - BACKFILL_POLL_WINDOW_SEC;
          const old = events
            .filter((e) => e.kind === 1059 && e.created_at < historyCutoff)
            .sort((a, b) => a.created_at - b.created_at);
          for (const event of old) {
            if (closed) break;
            await onWrap(event, false);
          }
          log.info("phantomchat: group history pulled", { wraps: old.length });
        });
      }

      let sub = transport.subscribeGiftWraps(publicKeyHex, deliver, goLive);

      // EMOJI REACTIONS. Plaintext NIP-25 kind-7 (added) / NIP-09 kind-5
      // (removed) events p-tagged to us, delivered on the SAME subscription as
      // gift-wraps (see the widened filter in transport.subscribeGiftWraps) and
      // routed here from onWrap's kind branch. Each becomes a ChannelMessage
      // carrying a `reaction` — the server routes THOSE to the wake-but-silent
      // reaction path instead of a normal turn. Gated on the ARRIVAL-TIME
      // `live` (same reason as messages: a reaction queued before EOSE must not
      // wake a turn just because EOSE fired while it waited).
      const handleReaction = (
        event: NTNostrEvent,
        liveAtArrival: boolean,
      ): void => {
        if (closed || !liveAtArrival) return;
        if (!remember(seenReactionIds, event.id)) return;
        const tags = (event.tags ?? []) as string[][];
        const eTargets = tags
          .filter((t) => t[0] === "e" && typeof t[1] === "string" && t[1]!.length > 0)
          .map((t) => t[1]!);

        if (event.kind === 7) {
          // NIP-25: content is the emoji; "+"/"" = like, "-" = dislike. The
          // reacted event is the LAST `e` tag (NIP-25 ordering convention).
          const targetId = eTargets[eTargets.length - 1];
          if (!targetId) return;
          const raw = typeof event.content === "string" ? event.content.trim() : "";
          const emoji = raw === "" || raw === "+" ? "👍" : raw === "-" ? "👎" : raw;
          const reactorHex = (event.pubkey ?? "").toLowerCase();
          if (!reactorHex) return;
          // In a DM the reactor IS the peer, so the thread key is their hex —
          // the same key the outbound recorder used when we sent the message.
          reactionById.set(event.id, { conversationId: reactorHex, emoji });
          const reaction: ChannelReaction = {
            conversationId: reactorHex,
            senderId: reactorHex,
            targetMessageId: targetId,
            emoji,
            action: "added",
          };
          queue.push({ conversationId: reactorHex, senderId: reactorHex, text: "", reaction });
          wake?.();
          return;
        }

        if (event.kind === 5) {
          // NIP-09 delete: names the removed reaction's event id in an `e` tag.
          // We can only interpret it when we saw the original kind-7 (so we know
          // the emoji + thread); an unknown id is silently ignored.
          for (const removedId of eTargets) {
            const prior = reactionById.get(removedId);
            if (!prior) continue;
            const reaction: ChannelReaction = {
              conversationId: prior.conversationId,
              senderId: prior.conversationId,
              // We don't retain the reacted MESSAGE id across the delete; the
              // removal envelope leans on the emoji + history instead.
              targetMessageId: removedId,
              emoji: prior.emoji,
              action: "removed",
            };
            queue.push({
              conversationId: prior.conversationId,
              senderId: prior.conversationId,
              text: "",
              reaction,
            });
            wake?.();
          }
          return;
        }
      };

      // P2P INBOUND. Register `onWrap` as the sink for gift-wraps that arrive
      // over the WebRTC data channel (when P2P is wired). A direct wrap then runs
      // the SAME ingest as a relay one — dedup by wrap/rumor id means a message
      // that lands over BOTH transports still runs exactly one turn, and the
      // live-gate applies uniformly. Cleared in `finally` so a stopped listener
      // never receives a frame. No-op when `inboundSink` is absent (relay-only).
      input.inboundSink?.setSink(deliver);

      // SELF-HEAL WATCHDOG. `enablePing` (set on the pool) keeps idle sockets
      // warm so they aren't dropped for inactivity — that alone fixes the common
      // "ignores the first DM after idle" case. But a HARD drop (relay restart,
      // network blip, or a ping-timeout force-close) deletes the relay from the
      // pool with reconnect OFF, tearing its gift-wrap subscription down for
      // good. So we poll connection health and, when fewer relays are connected
      // than configured, re-arm a fresh subscription. A fresh subscribeGiftWraps
      // reconnects the dropped relay (nostr-tools' ensureRelay) and re-sends our
      // REQ with the correct WIDE `since` — crucially NOT nostr-tools' own
      // reconnect, which narrows `since` to lastEmitted+1 and would silently drop
      // gift-wraps backdated up to 48h. `live` stays true and the dedup sets
      // persist across the re-arm, so the backlog this replays is silently
      // consumed — never a re-reply. No-op when the pool can't report status
      // (in-memory test fakes return undefined).
      const expectedRelays = transport.relays.length;
      // EDGE-TRIGGERED. Re-arm only when the connected count FELL since the last
      // check, not on every tick a relay stays down. A re-arm reconnects dropped
      // relays (ensureRelay), so a healthy recovery returns the count to
      // `expectedRelays` and no further re-arm fires. But if a relay is
      // persistently dead the count plateaus below expected — level-triggering
      // there would re-subscribe (and replay 49h of backlog on) the HEALTHY
      // relays every interval forever. Edge-triggering re-arms once per drop and
      // then waits for either recovery or a further drop. The surviving relays
      // carry traffic in the meantime (a DM publishes to all of them).
      let lastConnected = expectedRelays;
      const healCheck = (): void => {
        if (closed) return;
        const connected = transport.connectedRelayCount();
        if (connected === undefined) return;
        if (connected < expectedRelays && connected < lastConnected) {
          log.info("phantomchat: relay(s) dropped — re-arming gift-wrap subscription", {
            connected,
            expected: expectedRelays,
          });
          try {
            sub.close();
          } catch {
            // already torn down by the hard close — re-arm anyway.
          }
          sub = transport.subscribeGiftWraps(publicKeyHex, deliver, goLive);
        }
        lastConnected = connected;
      };
      const healTimer = setInterval(healCheck, healCheckMs);

      // CATCH-UP POLL. The delivery backbone. A relay can silently fail to PUSH
      // a freshly-published wrap to our already-live subscription — the proven
      // cause of the "first message ghosts" bug — yet the wrap still PERSISTS on
      // the relay. So we periodically PULL the last BACKFILL_POLL_WINDOW_SEC of
      // gift-wraps and run each through the SAME onWrap. Dedup (wrap id + rumor
      // id) makes overlap with the live push free, so a message the push dropped
      // self-heals within one interval. Only runs once live (pre-EOSE results
      // would be dropped by the live-gate anyway) and never overlaps itself.
      let polling = false;
      const backfillPoll = async (): Promise<void> => {
        if (closed || !live || polling) return;
        polling = true;
        try {
          const since =
            Math.floor(Date.now() / 1000) - BACKFILL_POLL_WINDOW_SEC;
          const events = await transport.fetchGiftWrapsSince(
            publicKeyHex,
            since,
          );
          for (const event of events) {
            if (closed) break;
            deliver(event);
          }
        } catch (e) {
          log.debug("phantomchat: catch-up poll failed", {
            error: (e as Error).message,
          });
        } finally {
          polling = false;
        }
      };
      const pollTimer = setInterval(() => {
        void backfillPoll();
      }, backfillPollMs);

      const onAbort = (): void => {
        closed = true;
        wake?.();
      };
      if (signal) {
        if (signal.aborted) onAbort();
        else signal.addEventListener("abort", onAbort, { once: true });
      }

      try {
        while (!closed) {
          while (queue.length > 0) {
            yield queue.shift()!;
          }
          if (closed) break;
          // Park until a wrap arrives or we're aborted.
          await new Promise<void>((resolve) => {
            wake = resolve;
          });
          wake = undefined;
        }
        // Drain anything that landed between the last check and abort.
        while (queue.length > 0) {
          yield queue.shift()!;
        }
      } finally {
        await input.voiceModels?.close();
        clearTimeout(liveFallback);
        clearInterval(healTimer);
        clearInterval(pollTimer);
        if (signal) signal.removeEventListener("abort", onAbort);
        input.inboundSink?.setSink(null);
        sub.close();
      }
    },
  };
}
