/**
 * phantomchat server loop.
 *
 * The phantomchat analogue of `runTelegramServer`: consume the channel's
 * inbound stream (`channel.listen()`), apply the AUTH GATE, run the
 * channel-agnostic `runTurn`, and stream the reply back as a sequence of
 * NIP-17 bubbles. It runs ALONGSIDE the Telegram listeners (see cli/run.ts).
 *
 * Differences from Telegram, by design:
 *   - Same streaming model as Telegram: the reply is split into markdown-aware
 *     bubbles by the shared StreamSegmenter and progress narration
 *     ("checking your calendar…") is sent as its own bubbles before tool calls
 *     (toolNarration ON), so the user sees live progress instead of one long
 *     wait. Each bubble is its own NIP-17 wrap.
 *   - Slash commands (/stop, /reset, /status, /harness, /coder, /update,
 *     /restart, /help) work via the shared `handleSlashCommand` dispatcher,
 *     handled inline so /stop reaches a turn hung in the per-conversation chain.
 *     DM-only (group "/…" lines fall through to a normal turn). No Telegram
 *     `setMyCommands` menu — Nostr has no command-registration API.
 *   - Voice replies work in DMs and groups. No outbound attachments.
 *   - The trust perimeter gates on the CRYPTOGRAPHIC sender (rumor.pubkey,
 *     surfaced as `senderId`), never on the envelope `from` field.
 */

import { CardCapabilityTracker, renderCardActionMessage, stripOpenUiCards } from "../openui.ts";
import {
  ACTIVITY_INSTRUCTION,
  shouldFlushActivity,
  ActivityFeed,
} from "./activity.ts";
import {
  HoldThreadRelay,
  groupHoldLine,
  holdCount,
  startHoldRelay,
} from "../../lib/holdRelay.ts";
import { homedir } from "node:os";
import type { Config } from "../../config.ts";
import { DEFAULT_CHATTINESS, DEFAULT_TELEGRAM_STREAMING, personaDir } from "../../config.ts";
import {
  SECRET_GROUP_REFUSAL,
  SECRET_NOT_OWNER,
  SECRET_USAGE,
  secretNameRefusal,
  secretNoteTurns,
  secretValueRefusal,
  storeVaultSecret,
  type StoreVaultSecretResult,
} from "./vaultSecret.ts";
import type { Harness } from "../../harnesses/types.ts";
import type { WriteSink } from "../../lib/io.ts";
import { log } from "../../lib/logger.ts";
import { isSilenceToken } from "../../lib/silence.ts";
import { resolveNarrationEnabled } from "../../lib/chattiness.ts";
import type { MemoryStore } from "../../memory/store.ts";
import { runTurn } from "../../orchestrator/turn.ts";
import { generateRecoveryReply } from "../../orchestrator/recovery.ts";
import { makeRetriever } from "../../orchestrator/retrieval.ts";
import {
  makeDurableFactPuller,
  makeFactExtractor,
} from "../../orchestrator/durableFacts.ts";
import { makeScreener, type ScreenVerdict } from "../../orchestrator/screen.ts";
import { makeTurnIndexer } from "../../orchestrator/turnIndexer.ts";
import {
  type ActiveTurnHandle,
  handleSlashCommand,
  slashCommandTarget,
} from "../commands.ts";
import type { LifecycleAccount } from "../../lib/lifecycleBroadcast.ts";
import { ConversationBacklog } from "../core/backlog.ts";
import {
  CHAT_REPLY_INSTRUCTION,
  PHANTOMCHAT_INSTRUCTION,
  PHANTOMCHAT_TEAM_INSTRUCTION,
  PHANTOMCHAT_CARDS_INSTRUCTION,
  VOICE_REPLY_INSTRUCTION,
  voiceUnavailableMessage,
} from "../core/prompts.ts";
import { getPublicKey } from "nostr-tools/pure";
import { npubEncode } from "../../lib/nostrIdentity.ts";
import type { Channel, ChannelMessage } from "../core/types.ts";
import { RecentOutbound, runReactionTurn } from "../core/reactions.ts";
import {
  type GroupMember,
  RETITLE_FIRST_TURN,
  RETITLE_LAST_TURN,
  renderGroupContext,
  unmatchedMentions,
  unmatchedNotice,
} from "../core/groupContext.ts";
import { GroupStateStore } from "./groupState.ts";
import {
  decideGroupReply,
  formatGroupContext,
  formatGroupContextLine,
  GROUP_BUFFER_MAX,
  GROUP_BUFFER_TEXT_MAX,
  type GroupChatState,
  matchAtMentions,
  matchPersonaNames,
  MAX_WHOLE_HANDOFF_BYTES,
  PHANTOM_HANDOFF_BUDGET,
} from "../core/routing.ts";
import {
  hasTextSubstance,
  splitIntoSegments,
  StreamSegmenter,
} from "../streamSegmenter.ts";
import {
  createNarrationController,
  resolveOutgoingSuffix,
  resolveSpokenReply,
  splitSpokenHandoff,
  voiceNoteSegments,
  segmenterOptionsFor,
} from "../core/streaming.ts";
import type { ServiceControl } from "../../lib/systemd.ts";
import type { NostrProfileMeta, PhantomchatTransport } from "./transport.ts";
import { sttSupport, synthesize, transcribe, ttsSupported } from "../../lib/audio.ts";
import {
  clearReplyModeOverride,
  DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
  getReplyModeOverride,
  normalizeReplyModeRequest,
  type ReplyMode,
  type ReplyModeRequest,
  setReplyModeOverride,
  touchReplyModeOverride,
} from "../../lib/replyMode.ts";
import { DEFAULT_STT_TIMEOUT_MS } from "../../lib/voice.ts";
import { warmSymmetricKeyCache } from "../../lib/nostrCrypto.ts";
import { fetchAndDecryptBlossom } from "./blossomFetch.ts";
import { inboxDir, sanitizeEnvelopeField } from "../telegram/parse.ts";
import { renderRelayMessage } from "./relayEnvelope.ts";
import {
  MediaCaptionCoalescer,
  type MediaCaptionDispatchOptions,
} from "./mediaCaptionCoalescer.ts";
import { mkdir, writeFile } from "node:fs/promises";
import { drainRedactionCleanup, purgeDeletedMessages } from "./messageDelete.ts";
import { join } from "node:path";
import {
  abortReasonString,
  persistInterruptedTurn,
} from "../core/interrupted.ts";

/**
 * Outcome of the auth gate for one inbound message (#400).
 *
 *   "trusted" — an allow-listed principal: commands are commands.
 *   "relay"   — an allow-listed bridge: answered, but threat-screened and
 *               never granted principal authority.
 *   "drop"    — not allowed at all: ignored silently.
 */

/**
 * Slash commands a principal may run inside a PhantomChat GROUP (#801). Only
 * the ones scoped to the group thread itself; process-level commands
 * (/restart, /update, /model, …) stay DM-only so a group line can never bounce
 * the process.
 */
const GROUP_SLASH_COMMANDS: ReadonlySet<string> = new Set(["/reset", "/stop"]);

/** "/Reset@robbie now" → "/reset". */
function slashCommandName(text: string): string {
  const head = text.trim().split(/\s+/)[0] ?? "";
  return head.split("@")[0]!.toLowerCase();
}

export type SenderTier = "trusted" | "relay" | "open" | "drop";

// Don't download absurdly large attachments. The harness reads from the inbox;
// a multi-hundred-MB blob would blow memory + disk for little benefit.
const MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;


// Local sleep — spaces out consecutive bubbles so the PWA renders them as a
// readable sequence rather than a single burst (mirrors core/engine.ts).
function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// Map a mime type to a file extension for the inbox filename (the envelope
// carries no original name). Falls back to the mime subtype, then the kind.
function extForMime(mime: string, kind: string): string {
  const m = ((mime || "").split(";")[0] ?? "").trim().toLowerCase();
  const map: Record<string, string> = {
    "image/jpeg": "jpg",
    "image/png": "png",
    "image/gif": "gif",
    "image/webp": "webp",
    "video/mp4": "mp4",
    "video/webm": "webm",
    "video/quicktime": "mov",
    "audio/ogg": "ogg",
    "audio/mpeg": "mp3",
    "audio/wav": "wav",
    "application/pdf": "pdf",
  };
  if (map[m]) return map[m];
  const sub = m.includes("/") ? m.slice(m.indexOf("/") + 1) : "";
  return /^[a-z0-9]{1,8}$/.test(sub) ? sub : kind === "image" ? "jpg" : kind === "video" ? "mp4" : "bin";
}

// Bound the voice fetch+decrypt+transcribe step. A hung Blossom fetch or STT
// request would otherwise never settle and wedge this peer's serial turn chain
// forever (the Telegram engine guards its STT the same way).
function withTimeout<T>(p: Promise<T>, ms: number): Promise<T> {
  return Promise.race([
    p,
    new Promise<T>((_, reject) =>
      setTimeout(() => reject(new Error(`timed out after ${ms}ms`)), ms),
    ),
  ]);
}

export interface RunPhantomchatServerInput {
  /**
   * Test seam: write a vault secret (see vaultSecret.ts). Defaults to the
   * persona vault under `config.personasDir`.
   */
  storeVaultSecret?: (
    personaDir: string,
    name: string,
    value: string,
  ) => Promise<StoreVaultSecretResult>;
  config: Config;
  /**
   * Every persona this daemon actually started — Telegram listeners AND
   * PhantomChat identities, deduped (phantombot#439). `/status` reports this
   * verbatim: reconstructing the roster from `default_persona` +
   * `autostart_personas` would omit legacy `[channels.telegram.personas.*]`
   * listeners and any PhantomChat persona, so a multi-persona process could
   * report itself as single-persona. Absent (tests, embedded callers) means
   * "unknown" and the roster line is derived from config as a fallback.
   */
  runningPersonas?: string[];
  /**
   * Persona -> Telegram account map for the whole process (phantombot#519).
   * Handed to the lifecycle broadcast so a sibling's heads-up goes through
   * ITS OWN bot, never this listener's.
   */
  lifecycleAccounts?: LifecycleAccount[];

  memory: MemoryStore;
  harnesses: Harness[];
  agentDir: string;
  persona: string;
  /**
   * The phantomchat channel to drive. Provided so tests can inject a channel
   * backed by an in-memory pool; production builds it from the resolved
   * identity + transport in cli/run.ts.
   */
  channel: Channel<PhantomchatTransport>;
  /**
   * Decoded allowlist: lowercase 64-char hex pubkeys permitted to talk to the
   * bot. Non-empty = only these are answered. Empty = see `tofu`.
   */
  allowedHex: string[];
  /**
   * OPTIONAL relay tier (#400): hex pubkeys of BRIDGE bots that forward traffic
   * from other networks (Matrix, Slack, a meeting room) into phantomchat.
   *
   * A relay npub is answered but is NOT a principal. Its cryptographic identity
   * proves only which bridge sent the bytes — it says nothing about who spoke on
   * the far side, and that far side is open to strangers. So a relay sender runs
   * every turn UNTRUSTED: threat-screened, untrusted perimeter prompt, no slash
   * commands, no TOFU, no reaction turns, and a `shared` reply audience so
   * persona-private digests are never injected into a reply that goes back to a
   * room. An npub in BOTH lists resolves to relay — least privilege wins.
   */
  relayHex?: string[];
  /**
   * TEST SEAM: replace the threat screen used by UNTRUSTED (relay) turns.
   * Production leaves it undefined and the server builds the real screener via
   * `makeScreener`. Tests inject a stub so a relay-tier assertion doesn't have
   * to stand up a judge model.
   */
  screen?: (
    content: string,
    signal?: AbortSignal,
  ) => Promise<ScreenVerdict | undefined>;
  /**
   * OPTIONAL config seed for the group-addressing roster: persona names of other
   * bots that share groups with this one. Normally the roster is derived
   * automatically from group members' kind-0 profiles (any member whose NIP-24
   * `bot` flag is set contributes its display name), so this is only needed as a
   * deterministic override / cold-start seed. Merged with the auto-derived names;
   * this persona's own name is always included.
   */
  groupPersonaNames?: string[];
  /**
   * OPTIONAL config seed for the "ignore other bots" set: hex pubkeys of known
   * sibling bots. Normally a sender is recognised as a bot from its kind-0
   * `bot` flag (see `fetchProfiles`); this just force-marks specific pubkeys as
   * bots even before their profile resolves. A message from a bot is NEVER
   * replied to — in a group OR a 1:1 DM — which kills bot-to-bot cascades
   * (option (a)). Merged with the auto-detected bot set.
   */
  siblingBotHex?: string[];
  /**
   * Resolve kind-0 profiles for a set of lowercased hex pubkeys → metadata. The
   * server uses it to (a) recognise sibling bots via the NIP-24 `bot` flag so it
   * never replies to another bot, and (b) auto-derive the group name-addressing
   * roster from members' display names. Lazily called and cached. Production
   * binds it to `transport.fetchProfiles`; tests inject a stub. Absent → bot
   * detection falls back to the static `siblingBotHex` / `groupPersonaNames`
   * config alone (the pre-auto-resolve behaviour).
   */
  fetchProfiles?: (authors: string[]) => Promise<Map<string, NostrProfileMeta>>;
  /**
   * Trust-on-first-use. Only consulted when `allowedHex` is empty:
   *   - tofu true  → the FIRST sender is trusted, persisted via `persistTrust`,
   *     and the bot locks to it (every later stranger is dropped).
   *   - tofu false → open bot: answer anyone, but as the `"open"` tier — never
   *     a principal. Parallel to Telegram's empty `allowedUserIds`: every turn
   *     is untrusted and screened, no slash commands, no reaction turns. A
   *     loud startup warning is emitted by the caller.
   */
  tofu?: boolean;
  /**
   * Persist a TOFU-trusted sender (called once, when tofu fires). The caller
   * encodes the hex→npub and writes it into phantomchat.json (clearing tofu).
   * Best-effort: a rejection is logged but the sender is still trusted for the
   * life of this process. Omitted in tests that don't exercise persistence.
   */
  persistTrust?: (senderHex: string) => Promise<void>;
  /**
   * Our secret key. Used to pre-derive symmetric keys for all allowed peers
   * at startup (cache warming), so inbound v2 DMs can be decrypted even
   * though the sender used ephemeral envelope signing.
   */
  secretKey: Uint8Array;
  /** Stop after draining the currently-available messages. For tests. */
  /** Hold-notice poll interval (#768). Tests only; default HOLD_RELAY_POLL_MS. */
  holdRelayPollMs?: number;
  oneShot?: boolean;
  /** Phantom handoff budget (test seam). Default: PHANTOM_HANDOFF_BUDGET. */
  handoffBudget?: number;
  /**
   * ServiceControl override for the `/restart` slash command's afterSend.
   * Production leaves this undefined and `/restart` picks up
   * `defaultServiceControl()`; tests inject a stub so a `bun test` run never
   * invokes the host's real systemctl restart. Mirrors the Telegram engine's
   * input seam.
   */
  serviceControl?: ServiceControl;
  /** Hosted by the embeddable engine: refuse process-level slash commands. */
  embedded?: boolean;
  /** Signal to stop the loop cleanly (Ctrl-C / SIGTERM). */
  signal?: AbortSignal;
  out?: WriteSink;
  err?: WriteSink;
}

/**
 * Drive the phantomchat inbound loop until `signal` aborts (or, under
 * `oneShot`, until the stream yields no more immediately-available messages).
 *
 * Concurrency: like Telegram, turns are serialized PER conversation — a DM's
 * key is the sender hex, a group's is `group:<id>` — so one conversation's
 * history can't interleave, while different conversations run in parallel.
 * Each turn registers under `activeTurns` so the abort signal can tear it
 * down.
 */
export async function runPhantomchatServer(
  input: RunPhantomchatServerInput,
): Promise<void> {
  const { channel } = input;
  const transport = channel.transport;

  // Decoded allowlist as a set for O(1) membership. Mutable: TOFU adds the
  // first sender at runtime, after which the set is non-empty and locked.
  const allowedSet = new Set(input.allowedHex.map((h) => h.toLowerCase()));
  // RELAY tier (#400) — bridges. Immutable: TOFU never adds to this set, and
  // nothing promotes a relay into `allowedSet`.
  const relaySet = new Set((input.relayHex ?? []).map((h) => h.toLowerCase()));
  // TOFU is armed only when we start with an empty allowlist and tofu is on.
  let tofuArmed = allowedSet.size === 0 && input.tofu === true;

  // ===================== GROUP ADDRESSING + BOT DETECTION =====================
  // Mirrors the Telegram engine (core/engine.ts): in a group, every bot
  // receives every human message, but a bot must only SPEAK when addressed by
  // name or when it currently holds the thread; and a bot NEVER replies to
  // another bot (in a group OR a DM), which kills bot-to-bot cascades. The
  // decision is computed purely from the shared human-message stream
  // (decideGroupReply), so every bot converges with no coordination. State is
  // per-group, in-memory.
  const groupChats = new Map<string, GroupChatState>();
  const selfName = input.persona;

  // ===================== TEAM GROUPS =====================
  // A group the principal is in is a TEAM: every member the principal's own
  // latest message lists (humans and phantoms alike) is trusted there, and a
  // phantom may wake another phantom by @mentioning it. Membership is read only
  // from messages the principal signed, so a stranger cannot join by naming
  // the principal in a group of their own, and removing someone in the app
  // takes effect at the principal's next message. Keyed by conversationId.
  const teamRosters = new Map<string, Set<string>>();
  // Who can draw OpenUI cards, per conversation, by their latest message (the
  // card gate, see src/channels/openui.ts).
  const cardCaps = new CardCapabilityTracker();
  // Same tracker shape, separate capability: the activity bubble (activity.ts).
  const activityCaps = new CardCapabilityTracker();
  // Phantom handoffs since a human last spoke, per team group, plus whether the
  // pause notice for the current run already went out. Every phantom counts the
  // same stream (its own handoffs at send time, the others' on arrival), so the
  // count converges without coordination. In memory: a restart refills it.
  const handoffs = new Map<string, { count: number; pausedNotified: boolean }>();

  // ORDERING. Roster changes arrive out of order: a control can be delayed by a
  // relay, and a reconnect replays a backlog live. So each team keeps the time
  // of the member list it holds (`listAt`) and, per member, the time of the
  // latest removal (`removedAt`). A list older than the one held is dropped,
  // and a member removed at or after a list's own time is left off it: ties go
  // to the revocation, so an old add can never restore a removed phantom. A
  // phantom re-added later carries a newer time and comes back. In memory, like
  // the rosters: after a restart the principal's next message rebuilds both.
  const rosterOrder = new Map<string, { listAt: number; removedAt: Map<string, number>; deletedAt?: number }>();
  const orderFor = (conversationId: string) => {
    let o = rosterOrder.get(conversationId);
    if (!o) {
      o = { listAt: -Infinity, removedAt: new Map() };
      rosterOrder.set(conversationId, o);
    }
    return o;
  };
  /** Write the persisted recipient roster, newest source-event time winning.
   *  The in-memory ordering above is gone after a restart; the stored stamp
   *  keeps a delayed control from undoing a newer roster. */
  const persistRoster = (
    conversationId: string, members: string[], at: number | undefined,
  ): void => {
    const stamp = groupState.rosterAt(conversationId);
    if (at !== undefined && stamp !== undefined && at < stamp) return;
    groupState.setRoster(conversationId, members, at);
  };
  /** Replace a team's roster with a member list stamped `at`, unless a newer
   *  list is already held. Members removed at or after `at` stay out. */
  const applyRosterList = (
    conversationId: string, members: Set<string>, at: number | undefined,
  ): void => {
    const o = orderFor(conversationId);
    // An unstamped list (older builds) applies in arrival order, as before,
    // but is still filtered by every removal we know of.
    const when = at ?? Infinity;
    if (at !== undefined && at < o.listAt) return;
    // The group was deleted for everyone at or after this list: it cannot come
    // back from a stale create, add or principal message.
    if (o.deletedAt !== undefined && o.deletedAt >= when) return;
    // Our own removal at or after this list ends our team: an older list must
    // not make it a team again.
    if ((o.removedAt.get(ourHex) ?? -Infinity) >= when) return;
    for (const [hex, removedAt] of o.removedAt) {
      if (removedAt >= when) members.delete(hex);
    }
    // The same rule across a restart: the in-memory ordering above is gone,
    // but per-member removal times persist with the roster alongside the
    // full list's own stamp.
    for (const [hex, removedAt] of Object.entries(groupState.removals(conversationId) ?? {})) {
      if (removedAt >= when) members.delete(hex);
    }
    if (at !== undefined) o.listAt = at;
    teamRosters.set(conversationId, members);
    // Persist the CURRENT roster, not just the last-shown snapshot: a
    // group-bound task's outbound post encrypts to this list, so an add or
    // remove between turns must take effect for the next fire.
    persistRoster(conversationId, [...members], at);
    if (members.has(ourHex)) groupState.clearLeft(conversationId);
  };

  /** Record the member list of a group message a HUMAN principal sent. An
   *  allow-listed phantom does not define the team: only a person adds people. */
  const noteTeamRoster = async (msg: ChannelMessage): Promise<void> => {
    if (!msg.groupId || msg.reaction) return;
    const sender = msg.senderId.toLowerCase();
    if (!allowedSet.has(sender)) return;
    await ensureProfiles([sender]);
    if (isBot(sender)) return;
    const members = new Set((msg.groupMemberHexes ?? []).map((h) => h.toLowerCase()));
    members.add(sender);
    applyRosterList(msg.conversationId, members, msg.groupMembersAt);
  };

  /** Apply a membership change the app published as a group CONTROL. Same
   *  authority as noteTeamRoster: only a human principal's control counts. In
   *  practice that is the principal's app acting as the group's admin — on a
   *  tap, or on a phantom's request (`phantombot group`, docs in phantomchat
   *  docs/GROUP-REQUESTS.md) — so an added phantom is trusted, and can be
   *  @mentioned, at once instead of at the principal's next message. A create
   *  or add carries the full list and replaces the roster; a remove drops one
   *  member from a roster we already hold (and being removed ends our team).
   *  Both are ordered by the control's own time (see ORDERING above). */
  const noteTeamMembership = async (msg: ChannelMessage): Promise<void> => {
    const change = msg.groupMembership;
    if (!msg.groupId || !change) return;
    const sender = msg.senderId.toLowerCase();
    if (!allowedSet.has(sender) || relaySet.has(sender)) return;
    await ensureProfiles([sender]);
    if (isBot(sender)) return;
    if (change.members) {
      const members = new Set(change.members.map((h) => h.toLowerCase()));
      // The admin's list always holds the admin; a list that leaves out the
      // principal who sent it is not one we can vouch for.
      if (!members.has(sender)) return;
      // Resolve the members BEFORE the list becomes the roster (#830). Egress
      // reads it the moment it lands: isBot() on a cold pubkey is false, so a
      // phantom added mid-turn would not hold the reply for a whole handoff
      // and would be woken by the mention bubble alone.
      await ensureProfiles([...members]);
      applyRosterList(msg.conversationId, members, change.at);
    } else if (change.deleted) {
      // The group's admin deleted it for everyone (`group_delete`): it is gone,
      // so a group-bound task loop (cli/tick.ts) must stop rather than keep
      // posting into a group nobody else has.
      const o = orderFor(msg.conversationId);
      if (change.at < (o.deletedAt ?? -Infinity)) return;
      o.deletedAt = change.at;
      teamRosters.delete(msg.conversationId);
      groupState.markLeft(msg.conversationId);
      return;
    } else if (change.removed) {
      const removed = change.removed.toLowerCase();
      const o = orderFor(msg.conversationId);
      // A removal older than the list we hold is already reflected in it (or
      // superseded by a re-add); only the newest removal time is kept.
      if (change.at > (o.removedAt.get(removed) ?? -Infinity)) {
        o.removedAt.set(removed, change.at);
      }
      if (change.at < o.listAt) return;
      if (removed === ourHex) {
        teamRosters.delete(msg.conversationId);
        // Persisted so a group-bound task loop (cli/tick.ts) stops itself: a
        // phantom taken out of a group must not keep posting progress there.
        groupState.markLeft(msg.conversationId);
        return;
      }
      const roster = teamRosters.get(msg.conversationId);
      if (roster) {
        roster.delete(removed);
        // The removal's own time is kept PER MEMBER, not as the roster's
        // stamp: advancing rosterAt here would make an earlier removal of
        // ANOTHER member look stale across a restart, keeping a revoked
        // recipient. Only a full list moves rosterAt.
        if (
          groupState.roster(msg.conversationId) ?? groupState.seen(msg.conversationId)
        ) {
          groupState.applyRemoval(msg.conversationId, removed, change.at);
        } else {
          groupState.setRoster(msg.conversationId, [...roster]);
        }
        return;
      }
      // A COLD listener (a restart, or the group never messaged us in this
      // run) holds no in-memory team yet, but the persisted roster is still
      // the recipient list a bound loop post encrypts to: a removal for
      // somebody else must drop them from it, or the removed member keeps
      // receiving the loop's cards until a full list arrives. A group written
      // before `roster` existed carries only the last-shown member list
      // (`seen`), which a bound post still falls back to — so it counts too.
      if (!(groupState.roster(msg.conversationId) ?? groupState.seen(msg.conversationId))) return;
      groupState.applyRemoval(msg.conversationId, removed, change.at);
    }
  };

  // Group names and the member list each group was last shown, kept across a
  // restart. `unmatched` holds the names our last message in a group @mentioned
  // in vain, told to our next turn there.
  const groupState = new GroupStateStore(input.agentDir);
  const unmatched = new Map<string, string[]>();

  /** Record a group's name from a control message a HUMAN principal sent, the
   *  same rule as the roster: nobody else names a group for us. */
  const noteGroupName = async (msg: ChannelMessage): Promise<void> => {
    const sender = msg.senderId.toLowerCase();
    if (!msg.groupName || !allowedSet.has(sender) || relaySet.has(sender)) return;
    await ensureProfiles([sender]);
    if (isBot(sender)) return;
    groupState.setName(msg.conversationId, msg.groupName.name, msg.groupName.at);
    if (msg.groupName.kind) groupState.setKind(msg.conversationId, msg.groupName.kind);
  };

  /** A member as this phantom may describe it. Callers pass only hexes the
   *  principal's own message listed, so a profile name is vouched for here. */
  const groupMember = (hex: string): GroupMember => {
    const fallback = hex.slice(0, 8) + "…";
    if (hex === ourHex) return { kind: "self", name: selfName, fallback };
    const meta = profileCache.get(hex);
    const name = (meta?.name || meta?.display_name || "").trim() || undefined;
    // No profile means no bot flag either: never call that a principal.
    const kind = isBot(hex)
      ? "phantom"
      : !meta
        ? "unknown"
        : allowedSet.has(hex) && !relaySet.has(hex) ? "principal" : "human";
    return { kind, name, fallback };
  };

  /** The members of a team group, or undefined when it is not one. */
  const teamMembers = (conversationId: string): GroupMember[] | undefined => {
    const roster = teamRosters.get(conversationId);
    return roster ? [...roster].map(groupMember) : undefined;
  };

  /** The group block for one turn. Reading it marks the changes as told. */
  const takeGroupDetail = async (conversationId: string): Promise<string | undefined> => {
    const roster = teamRosters.get(conversationId);
    if (!roster) return undefined;
    const before = groupState.seen(conversationId);
    const removed = (before ?? []).filter((h) => !roster.has(h));
    await ensureProfiles([...roster, ...removed]);
    const vain = unmatched.get(conversationId);
    unmatched.delete(conversationId);
    groupState.setSeen(conversationId, [...roster]);
    const members = [...roster].map(groupMember);
    return renderGroupContext({
      name: groupState.name(conversationId),
      members,
      added: before ? [...roster].filter((h) => !before.includes(h)).map(groupMember) : [],
      removed: removed.map(groupMember),
      unmatched: vain,
      retitle: retitleDue(conversationId, members),
    });
  };

  /**
   * Should this turn be told to retitle its session? A prompt line alone was
   * skipped by busy phantoms, so the runtime says it at the moment it is due:
   * on this phantom's 1st and 2nd turn in a SESSION, while the title is still
   * the one it had at the first nudge. A rename (the phantom's, or a person's)
   * moves the title and ends it; the app refuses a title a person chose, so a
   * wasted request is the worst case. The class comes from the principal's
   * `group_create`; a conversation created before we recorded it counts as a
   * session when it holds exactly the principal and this phantom.
   */
  const retitleDue = (conversationId: string, members: GroupMember[]): string | undefined => {
    const turn = groupState.countTurn(conversationId);
    const kind = groupState.kind(conversationId);
    const looksLikeSession =
      kind === "session" ||
      (kind === undefined &&
        members.length === 2 &&
        members.some((m) => m.kind === "self") &&
        members.some((m) => m.kind === "principal"));
    if (!looksLikeSession || turn < RETITLE_FIRST_TURN || turn > RETITLE_LAST_TURN) return undefined;
    const name = groupState.name(conversationId);
    if (!name) return undefined;
    const nudged = groupState.nudgedName(conversationId);
    if (nudged === undefined) groupState.setNudgedName(conversationId, name);
    else if (nudged !== name) return undefined;
    return name;
  };

  /** Is `hex` on ANY team group's roster? For a delete-for-everyone, which
   *  arrives 1:1 and so carries no groupId to scope it. */
  const inAnyTeamRoster = (hex: string): boolean => {
    const h = hex.toLowerCase();
    for (const roster of teamRosters.values()) if (roster.has(h)) return true;
    return false;
  };

  /** Is the sender a member of a team group (not a principal DM, not a
   *  reaction)? */
  const isTeamMember = (msg: ChannelMessage): boolean =>
    !!msg.groupId &&
    !msg.reaction &&
    teamRosters.get(msg.conversationId)?.has(msg.senderId.toLowerCase()) === true;

  /** Does `text`, sent by `fromHex` into a team group, hand off to another
   *  phantom (an @mention of a phantom other than the sender)? */
  const isHandoff = (text: string, fromHex: string, memberHexes: string[]): boolean => {
    const from = fromHex.toLowerCase();
    const fromName = from === ourHex
      ? selfName
      : (profileCache.get(from)?.name || profileCache.get(from)?.display_name || "");
    const others = buildRoster(memberHexes).filter(
      (n) => n.toLowerCase() !== fromName.toLowerCase(),
    );
    return matchAtMentions(text, others).length > 0;
  };

  const countHandoff = (conversationId: string): number => {
    const h = handoffs.get(conversationId) ?? { count: 0, pausedNotified: false };
    h.count++;
    handoffs.set(conversationId, h);
    return h.count;
  };
  // Our own hex pubkey — excluded from the roster and always treated as a bot
  // (so the bot never replies to its own self-wrapped group echo).
  const ourHex = getPublicKey(input.secretKey).toLowerCase();
  // Shareable form of our own identity, shown on /status (see handleStatus).
  const ourNpub = npubEncode(ourHex);

  /**
   * The members a group reply must be wrapped for, read at SEND time (issues
   * #829, #830). The inbound member list is a SNAPSHOT taken from the message
   * that started the turn; a membership change applied after that message was
   * SENT only updates `teamRosters`. So a teammate added mid-turn (e.g.
   * `pbot_group add` then an @mention in the same reply) — or added while the
   * message waited in the coalescer or the per-peer queue — is absent from the
   * snapshot and silently dropped.
   *
   * Ordering is by the instants the changes carry, never by arrival or by a
   * snapshot taken when `handle()` runs: a member list applied AFTER the
   * inbound message's own instant (`listAt > groupMembersAt`) is the newer
   * authority, so fold the live roster in (adds included). At the same instant
   * or older, the inbound p-tags are the freshest view for this reply, and
   * unioning the roster would over-deliver — e.g. a batched phantom handoff
   * answers its requesters, not the whole room (see the batching tests).
   * Timestamps are what make a control that landed during the QUEUE WAIT count
   * (#830); a snapshot taken at turn start already contained it and missed the
   * change.
   *
   * Either way, drop anyone the roster records as removed at or after the
   * inbound list's own instant (an unstamped list loses to every known removal)
   * and ourselves (sendGroupMessage adds the self-wrap). A non-team group has
   * no roster, so this is exactly the old inbound ∪ { sender }.
   */
  const recipientsFor = (msg: ChannelMessage): string[] => {
    const set = new Set<string>(
      (msg.groupMemberHexes ?? []).map((h) => h.toLowerCase()),
    );
    set.add(msg.senderId.toLowerCase());
    const roster = teamRosters.get(msg.conversationId);
    const order = rosterOrder.get(msg.conversationId);
    const listAt = msg.groupMembersAt;
    if (roster && order && listAt !== undefined && order.listAt > listAt) {
      for (const h of roster) set.add(h);
    }
    if (order) {
      const since = listAt ?? Infinity;
      for (const [hex, removedAt] of order.removedAt) {
        // A member the roster still holds was re-added after the removal, so
        // keep it; only a removal the current roster does not contradict wins.
        if (!roster?.has(hex) && removedAt >= since) set.delete(hex);
      }
    }
    set.delete(ourHex);
    return [...set];
  };
  // OPTIONAL config seeds (pre-auto-resolve overrides). The roster always
  // contains our own name; sibling names/hexes are MERGED with what we resolve
  // from members' kind-0 profiles at decision time.
  const configRosterNames = input.groupPersonaNames ?? [];
  const configSiblingHex = new Set(
    (input.siblingBotHex ?? []).map((h) => h.toLowerCase()),
  );

  // ----- kind-0 profile cache (bot detection + name resolution) -----
  // Lazily populated via input.fetchProfiles; bounded refresh so an absent
  // profile (a human with no kind-0) isn't re-fetched on every message.
  const PROFILE_TTL_MS = 5 * 60 * 1000;
  const profileCache = new Map<string, NostrProfileMeta>();
  const profileFetchedAt = new Map<string, number>();
  const profileInFlight = new Map<string, Promise<void>>();

  /** Resolve (and cache) the kind-0 profiles for `hexes`, skipping ourselves and
   *  any pubkey fetched within PROFILE_TTL_MS. Concurrent fetches of the same
   *  author are de-duped. Best-effort — a failed/absent fetch leaves the cache
   *  empty for that author (treated as human/unknown by `isBot`). */
  const ensureProfiles = async (hexes: string[]): Promise<void> => {
    if (!input.fetchProfiles) return;
    const now = Date.now();
    const due = [...new Set(hexes.map((h) => h.toLowerCase()))].filter(
      (h) => h.length > 0 && h !== ourHex &&
        now - (profileFetchedAt.get(h) ?? 0) >= PROFILE_TTL_MS,
    );
    if (due.length === 0) return;
    const toFetch = due.filter((h) => !profileInFlight.has(h));
    if (toFetch.length > 0) {
      const p = (async () => {
        try {
          const got = await input.fetchProfiles!(toFetch);
          const t = Date.now();
          for (const h of toFetch) {
            profileFetchedAt.set(h, t);
            const meta = got.get(h);
            if (meta) profileCache.set(h, meta);
          }
        } catch (e) {
          log.warn("phantomchat: profile fetch failed (non-fatal)", {
            error: (e as Error).message,
          });
        }
      })();
      for (const h of toFetch) profileInFlight.set(h, p);
      void p.finally(() => {
        for (const h of toFetch) {
          if (profileInFlight.get(h) === p) profileInFlight.delete(h);
        }
      });
    }
    await Promise.all(
      due.map((h) => profileInFlight.get(h)).filter((x): x is Promise<void> => !!x),
    );
  };

  /** Is `hex` a bot? True for ourselves, any configured sibling, or any pubkey
   *  whose resolved kind-0 carries the NIP-24 `bot` flag. */
  const isBot = (hex: string): boolean => {
    const h = hex.toLowerCase();
    if (h === ourHex || configSiblingHex.has(h)) return true;
    return profileCache.get(h)?.bot === true;
  };

  /** Build the group name-addressing roster for a message: our own name + any
   *  configured sibling names + the display names of every OTHER member resolved
   *  as a bot. Deduped case-insensitively, order preserved. */
  const buildRoster = (memberHexes: string[]): string[] => {
    const names = [selfName, ...configRosterNames];
    for (const hex of memberHexes) {
      const h = hex.toLowerCase();
      if (h === ourHex) continue;
      const meta = profileCache.get(h);
      if (meta?.bot === true) {
        const n = meta.name || meta.display_name;
        if (n) names.push(n);
      }
    }
    const seen = new Set<string>();
    const out: string[] = [];
    for (const n of names) {
      const k = n.toLowerCase();
      if (n.length === 0 || seen.has(k)) continue;
      seen.add(k);
      out.push(n);
    }
    return out;
  };
  /** Does this group hold another bot besides us? The addressing gate engages
   *  only then; a lone bot answers everything. Shared by the live path and
   *  the history replay so both judge "alone" the same way. */
  const otherBotIn = (memberHexes: string[]): boolean =>
    buildRoster(memberHexes).length > 1 ||
    memberHexes.some((h) => h.toLowerCase() !== ourHex && isBot(h));


  // ===================== CACHE WARMING =====================
  // Warm the profile cache for known peers so a DM partner's bot-status is known
  // before their first message (avoids a cold-start fetch gating the first
  // reply). Fire-and-forget; group members are resolved lazily on first message.
  if (input.fetchProfiles && allowedSet.size > 0) {
    void ensureProfiles([...allowedSet]).catch(() => {});
  }
  // Pre-derive symmetric keys for all allowed peers so inbound v2 DMs
  // (which use ephemeral envelope signing) can be decrypted immediately.
  // Fire-and-forget: keys derived after the first unwrap will be picked up
  // by subsequent unwraps.
  if (allowedSet.size > 0) {
    void warmSymmetricKeyCache(input.secretKey, [...allowedSet]).catch((e) => {
      log.warn("phantomchat: cache warming failed (non-fatal)", {
        error: (e as Error).message,
      });
    });
  }

  const harnesses: Harness[] = [...input.harnesses];

  // Recent-outbound correlation map for emoji reactions (see core/reactions.ts).
  // A kind-7 reaction names the reacted message by its rumor id only, so we
  // remember each sent message's rumorId→text here (populated by the transport's
  // outbound recorder) and look it up when a reaction arrives.
  const recentOutbound = new RecentOutbound();
  transport.setOutboundRecorder?.((recipientHex, rumorId, text) => {
    recentOutbound.record(recipientHex, rumorId, text);
  });

  // Wall-clock when the server came up, for the /status uptime line.
  const serverStartedAt = Date.now();

  // In-flight turns keyed by conversationId (senderHex for a DM, `group:<id>`
  // for a group). A /stop or /reset slash command looks the peer up here and
  // aborts its controller; /status reads startTime + lastProgressNote. Mirrors
  // the Telegram engine's `activeTurns` map.
  const activeTurns = new Map<string, ActiveTurnHandle>();

  // Per-conversation promise chain so messages within one conversation stay
  // strictly ordered. Keyed on conversationId — NOT senderId: keying on the
  // sender serialized one person's DM behind their group message (and vice
  // versa), so a phantom busy coding in a group could not answer a DM from the
  // same person until that turn finished. Two conversations belong to two
  // different histories; they must not queue behind each other.
  const chains = new Map<string, Promise<void>>();
  const inFlight = new Set<Promise<void>>();
  // Epoch registry backing interrupt / `/stop` backlog flushes (#301). Keyed by
  // conversationId — the SAME key as `activeTurns`, the promise chain above and
  // the slash context, so an interrupt, a `/stop` and a `/status` all address
  // one queue.
  const backlog = new ConversationBacklog();

  // ===================== AUTH GATE =====================
  // Gate on the CRYPTOGRAPHIC sender (rumor.pubkey, carried as senderId — the
  // verifying unwrap proved it equals seal.pubkey and is signature-checked).
  // The envelope `from` field is NEVER consulted here: it's attacker-
  // controllable plaintext. A sender not in the allowlist is dropped SILENTLY
  // (info log only) — no reply, so the bot doesn't become an oracle that
  // confirms its own pubkey is live to strangers.
  //
  // Returns a TIER rather than a boolean (#400), because "may this sender talk
  // to us" and "does this sender command us" are different questions:
  //
  //   "trusted" — an allow-listed principal (or the TOFU claimant). Runs with
  //               the trusted SECURITY_PERIMETER block and skips the threat
  //               screen.
  //   "relay"   — an allow-listed BRIDGE. Answered, but every turn is untrusted
  //               and threat-screened; see the `relayHex` field doc.
  //   "open"    — any sender on an OPEN bot (empty allowlist, TOFU off).
  //               Answered, but never a principal: untrusted and screened like
  //               a relay, minus the relay envelope and the shared audience.
  //               This is Telegram's empty-allowlist semantics; "open" used to
  //               resolve to "trusted", which handed every stranger the
  //               trusted turn path AND the command path.
  //   "drop"    — stranger on a locked bot. Silently ignored.
  //
  // Every consumer asks `tier === "trusted"` for authority (the turn's
  // `trusted` flag, `principalAuthenticated` for slash commands, the reaction
  // path), so a new tier is untrusted by construction.
  //
  // RELAY IS CHECKED FIRST, so an npub present in both lists resolves to relay:
  // least privilege wins, and a mistaken double-entry can only ever de-escalate.
  // Factored out so the regular turn path (`handle`), the inline slash path
  // (`runSlash`) and the reaction path apply the identical gate.
  const authorize = (msg: ChannelMessage): SenderTier => {
    const senderHex = msg.senderId;
    const lowerHex = senderHex.toLowerCase();
    if (relaySet.has(lowerHex)) {
      log.info("phantomchat: relay-tier sender — untrusted turn", {
        persona: input.persona,
        sender: senderHex.slice(0, 12) + "…",
      });
      return "relay";
    }
    if (allowedSet.size > 0) {
      // A member of a team group the principal is in is trusted THERE (and only
      // there): the principal vouched for them by putting them in the group.
      if (!allowedSet.has(lowerHex) && isTeamMember(msg)) return "trusted";
      // Locked allowlist (configured, or already claimed by TOFU).
      if (!allowedSet.has(lowerHex)) {
        log.info("phantomchat: dropping message from non-allowed sender", {
          sender: senderHex.slice(0, 12) + "…",
        });
        return "drop";
      }
    } else if (tofuArmed) {
      // TRUST-ON-FIRST-USE. Claim this sender SYNCHRONOUSLY (before any await)
      // so a near-simultaneous second stranger sees a now-non-empty set and is
      // dropped — JS single-threading makes this block atomic vs other peers.
      tofuArmed = false;
      allowedSet.add(lowerHex);
      // Warm the symmetric key cache for this newly-trusted peer so future
      // inbound v2 DMs can be decrypted without waiting for a send.
      void warmSymmetricKeyCache(input.secretKey, [lowerHex]).catch(() => {});
      log.info("phantomchat: TOFU — trusted first sender and locked", {
        sender: senderHex.slice(0, 12) + "…",
      });
      if (input.persistTrust) {
        // Best-effort durable write; trust already stands in-memory regardless.
        void input.persistTrust(senderHex).catch((e) => {
          log.warn("phantomchat: failed to persist TOFU-trusted npub", {
            error: (e as Error).message,
          });
        });
      }
    } else {
      // Empty set + TOFU off = open bot. Answered (the caller warned at
      // startup), but nobody is the owner: same rule as Telegram's empty
      // `allowed_user_ids`.
      return "open";
    }
    return "trusted";
  };

  // Open groups for hold notices (#768), keyed by conversationId.
  const holdRelay = new HoldThreadRelay(input.agentDir);
  const holdGroups = new Map<string, { groupId: string; members: string[] }>();

  /** What a group message contributes to the catch-up buffer: its text
   *  (capped at GROUP_BUFFER_TEXT_MAX chars, so an untrusted member cannot
   *  bloat the preamble), or a short label for bare media. */
  const groupBufferText = (msg: ChannelMessage): string => {
    const t = (msg.text ?? "").trim();
    if (t.length > GROUP_BUFFER_TEXT_MAX) {
      return t.slice(0, GROUP_BUFFER_TEXT_MAX) + " …(truncated)";
    }
    if (t.length > 0) return t;
    return msg.media ? `[${msg.media.kind}]` : "";
  };

  /** Is this sender's kind-0 name safe to show? Only for keys our config
   *  vouches for (allow-listed or configured sibling), or for a member of
   *  THIS conversation's team roster. Team vouching is scoped to the group the
   *  message is in: membership of one team must not vouch a self-asserted name
   *  in any other group. Nostr names are self-asserted, so anyone else is
   *  labelled by short hex: a stranger named "andrew" must not read as the
   *  principal. */
  const nameVouched = (hex: string, conversationId: string | undefined): boolean => {
    const h = hex.toLowerCase();
    if (allowedSet.has(h) || configSiblingHex.has(h)) return true;
    if (conversationId !== undefined && teamRosters.get(conversationId)?.has(h) === true) return true;
    return false;
  };

  /** Buffer label for a sender: its kind-0 name when vouched and resolved,
   *  else the short hex. formatGroupContext sanitises it. */
  const senderLabel = (hex: string, conversationId: string | undefined): string => {
    const short = hex.slice(0, 8) + "…";
    if (!nameVouched(hex, conversationId)) return short;
    const meta = profileCache.get(hex.toLowerCase());
    const name = (meta?.name || meta?.display_name || "").trim();
    return name.length > 0 ? name : short;
  };

  /** OBSERVE-ONLY path for group messages we will never answer: sibling bots
   *  and non-allowed members. Their words join the catch-up buffer so the next
   *  turn this bot IS addressed in reads the whole room. Only buffers into a
   *  group that already has state, i.e. one an authorised sender opened with
   *  us; a stranger's own group never gets a buffer. Never replies, never
   *  touches routing (`lastAddressed`). */
  const observeGroupMessage = async (msg: ChannelMessage): Promise<void> => {
    if (!msg.groupId) return;
    const hex = msg.senderId.toLowerCase();
    if (hex === ourHex) return;
    if (!groupChats.has(msg.conversationId)) return;
    const text = groupBufferText(msg);
    if (text.length === 0) return;
    // Only fetch kind-0 for keys whose name we would show; a stranger must not
    // make us fetch profiles of its choosing.
    if (nameVouched(hex, msg.conversationId)) await ensureProfiles([hex]);
    // Deleted already (a tombstone from before a restart, or a delete that
    // landed during the await above): never buffer it.
    if (await deletedIdOf(hex, ledgerIds(msg))) return;
    const state = groupChats.get(msg.conversationId);
    if (!state) return;
    if (deletedInProcess(hex, ledgerIds(msg))) return;
    const entry = quietEntry(msg, senderLabel(hex, msg.conversationId), text);
    state.buffer.push(entry);
    while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
    await recordContextLedger(msg, entry);
  };

  /** HISTORY path: a group message read back from the relays after a restart
   *  (msg.history). Refills the catch-up buffer the restart wiped and replays
   *  human messages into lastAddressed (below); never runs a turn or sends a
   *  receipt. Same trust rule as live: only an
   *  allow-listed sender opens a group's buffer, everyone else is buffered only
   *  into a group that already has one. Our own message is a marker: everything
   *  buffered before it was already in a turn we answered, so it is marked
   *  delivered instead of being replayed in the next preamble. */
  const recordGroupHistory = async (msg: ChannelMessage): Promise<void> => {
    if (!msg.groupId) return;
    const hex = msg.senderId.toLowerCase();
    if (hex === ourHex) {
      const state = groupChats.get(msg.conversationId);
      if (state) for (const e of state.buffer) e.delivered = true;
      return;
    }
    if (allowedSet.has(hex) && !groupChats.has(msg.conversationId)) {
      groupChats.set(msg.conversationId, { lastAddressed: [], buffer: [] });
    }
    await observeGroupMessage(msg);
    // Routing replay: a restart wipes lastAddressed, so rebuild it from the
    // replayed HUMAN messages (oldest first) the way the live path would have
    // left it. Without this, a phantom that was alone in a session when the
    // principal last spoke forgets it was "the one being talked to", and after
    // a second phantom joins an un-named follow-up reaches nobody. A phantom's
    // message never moves the thread (same as live), and nothing here runs a
    // turn or sends anything.
    const state = groupChats.get(msg.conversationId);
    if (!state || isBot(hex)) return;
    if (!allowedSet.has(hex) && !isTeamMember(msg)) return;
    const memberHexes = msg.groupMemberHexes ?? [];
    await ensureProfiles(memberHexes);
    if (!otherBotIn(memberHexes)) {
      state.lastAddressed = [selfName];
      return;
    }
    const matched = matchPersonaNames(msg.text ?? "", buildRoster(memberHexes));
    if (matched.length > 0) state.lastAddressed = matched;
  };

  const handoffBudget = input.handoffBudget ?? PHANTOM_HANDOFF_BUDGET;
  const admitPhantomWake = async (msg: ChannelMessage): Promise<boolean> => {
    if (authorize(msg) === "drop") return false;
    const senderHex = msg.senderId;
    const memberHexes = msg.groupMemberHexes ?? [];
    await ensureProfiles([senderHex, ...memberHexes]);
    let wokenByPhantom = false;
    if (isBot(senderHex) && isTeamMember(msg) && senderHex.toLowerCase() !== ourHex) {
      if (isHandoff(msg.text ?? "", senderHex, memberHexes)) {
        const count = countHandoff(msg.conversationId);
        const forUs = matchAtMentions(msg.text ?? "", [selfName]).length > 0;
        if (forUs && count <= handoffBudget) {
          wokenByPhantom = true;
        } else if (forUs) {
          const h = handoffs.get(msg.conversationId)!;
          if (!h.pausedNotified) {
            h.pausedNotified = true;
            const others = new Set<string>(memberHexes);
            others.add(senderHex.toLowerCase());
            await transport
              .sendGroupMessage(
                msg.groupId!,
                [...others],
                `⏸ Paused: ${handoffBudget} phantom handoffs since a human spoke. Say "continue" to carry on.`,
              )
              .catch((e: unknown) =>
                log.warn("phantomchat: pause notice failed", {
                  error: (e as Error).message,
                }),
              );
          }
          log.info("phantomchat: phantom handoff budget spent — pausing", {
            persona: input.persona,
            group: msg.groupId,
            count,
          });
        }
      }
    }
    return wokenByPhantom;
  };

  /** One extra message in a coalesced phantom turn. `chatter` did not mention us. */
  type BatchItem = { msg: ChannelMessage; chatter: boolean };
  // ===================== INBOUND MESSAGE LEDGER =====================
  // Every id a message is known by: the app id (receipts), the rumor id (what
  // the app names in a delete-notification) and the app and rumor ids of a
  // message the coalescer absorbed.
  const ledgerIds = (msg: ChannelMessage, alsoReceipt?: string[]): string[] =>
    [msg.messageId, msg.rumorId, ...(msg.absorbedRumorIds ?? []), ...(alsoReceipt ?? [])].filter(
      (id): id is string => typeof id === "string" && id.length > 0,
    );
  const ledgerConversation = (msg: ChannelMessage): string =>
    msg.groupId
      ? `phantomchat:group:${msg.groupId}`
      : `phantomchat:${msg.senderId.toLowerCase()}`;
  // Note where a message lands (a hash of its text block, never the text) so a
  // later delete-for-everyone from the same sender can redact it. Best-effort:
  // the ledger must never break a turn.
  const recordLedger = async (
    msg: ChannelMessage,
    ids: string[],
    text: string,
    kind: "turn" | "context",
    attachmentPath?: string,
  ): Promise<void> => {
    if (ids.length === 0 || text.length === 0) return;
    try {
      await input.memory.recordInboundMessage({
        persona: input.persona,
        sender: msg.senderId,
        messageIds: ids,
        conversation: ledgerConversation(msg),
        text,
        kind,
        ...(attachmentPath ? { attachmentPath } : {}),
      });
    } catch (e) {
      log.debug("phantomchat: ledger record failed", {
        error: (e as Error).message,
      });
    }
  };
  type BufferEntry = GroupChatState["buffer"][number];
  // A group message this bot stays quiet on: its catch-up buffer entry carries
  // the sender and ids, so a delete can take it out before it reaches a turn.
  const quietEntry = (msg: ChannelMessage, from: string, text: string): BufferEntry => {
    const ids = ledgerIds(msg);
    return {
      from,
      text,
      delivered: false,
      sender: msg.senderId.toLowerCase(),
      ...(ids.length > 0 ? { ids } : {}),
    };
  };
  // ...and the ledger gets the exact catch-up LINE it will become, so a
  // delete after that line reached a turn can still find it. Phantoms never
  // delete, so their chatter writes no row.
  const recordContextLedger = async (
    msg: ChannelMessage,
    entry: BufferEntry,
  ): Promise<void> => {
    if (!entry.ids || isBot(msg.senderId)) return;
    await recordLedger(msg, entry.ids, formatGroupContextLine(entry), "context");
  };
  // Tombstone lookup; a failure reads as "not deleted" (never blocks a turn).
  const deletedIdOf = async (
    sender: string,
    ids: string[],
  ): Promise<string | undefined> => {
    if (ids.length === 0) return undefined;
    try {
      return await input.memory.isInboundMessageDeleted(input.persona, sender, ids);
    } catch {
      return undefined;
    }
  };
  // Re-apply a delete that landed while a message was queued or its turn was
  // running: the tombstone is there, and the turn has now persisted. Runs for
  // the message the turn answered and for every catch-up line it carried.
  const reapplyDeletes = async (sender: string, ids: string[]): Promise<void> => {
    const deleted = await deletedIdOf(sender, ids);
    if (!deleted) return;
    await purgeDeletedMessages({
      memory: input.memory,
      persona: input.persona,
      sender,
      messageIds: [deleted],
    });
  };
  // A delete-for-everyone also takes the message out of every catch-up buffer,
  // so a quiet group message never reaches a later turn once it is deleted.
  // Every (sender, id) deleted since this process started, written
  // SYNCHRONOUSLY when the delete is routed. The group buffer checks it in its
  // await-free sections, so a delete that lands before its quiet message is
  // buffered (or while that message waits in the queue) still keeps the line
  // out of the next turn. Bounded; the persisted tombstones cover the rest.
  const deletedKeys = new Set<string>();
  const DELETED_KEYS_MAX = 10_000;
  const noteDeleted = (sender: string, messageIds: string[]): void => {
    const who = sender.toLowerCase();
    for (const id of messageIds) {
      deletedKeys.delete(`${who}\n${id}`);
      deletedKeys.add(`${who}\n${id}`);
    }
    for (const k of deletedKeys) {
      if (deletedKeys.size <= DELETED_KEYS_MAX) break;
      deletedKeys.delete(k);
    }
  };
  const deletedInProcess = (sender: string, ids: string[]): boolean => {
    const who = sender.toLowerCase();
    return ids.some((id) => deletedKeys.has(`${who}\n${id}`));
  };
  const dropDeletedFromBuffers = (sender: string, messageIds: string[]): number => {
    const wanted = new Set(messageIds);
    const who = sender.toLowerCase();
    let dropped = 0;
    for (const state of groupChats.values()) {
      const keep = state.buffer.filter(
        (e) => !(e.sender === who && e.ids?.some((id) => wanted.has(id))),
      );
      dropped += state.buffer.length - keep.length;
      if (keep.length !== state.buffer.length) state.buffer = keep;
    }
    return dropped;
  };

  const handle = async (
    msg: ChannelMessage,
    alsoReceipt?: string[],
    phantomBatch?: BatchItem[],
  ): Promise<void> => {
    // Catch-up lines this turn carried (sender + ids), for the re-check below.
    const contextCarried: Array<{ sender: string; ids: string[] }> = [];
    try {
      await handleInner(msg, alsoReceipt, phantomBatch, contextCarried);
    } finally {
      await reapplyDeletes(msg.senderId, ledgerIds(msg, alsoReceipt)).catch(() => {});
      for (const c of contextCarried) {
        await reapplyDeletes(c.sender, c.ids).catch(() => {});
      }
    }
  };

  const handleInner = async (
    msg: ChannelMessage,
    alsoReceipt: string[] | undefined,
    phantomBatch: BatchItem[] | undefined,
    contextCarried: Array<{ sender: string; ids: string[] }>,
  ): Promise<void> => {
    // A batch can contain messages sent to different subsets of this group.
    // The reply must reach every requester, not just the first rumor's peers.
    if (phantomBatch?.length) {
      const members = new Set(msg.groupMemberHexes ?? []);
      for (const { msg: extra, chatter } of phantomBatch) {
        if (chatter) continue; // overheard, not a requester
        members.add(extra.senderId.toLowerCase());
        for (const member of extra.groupMemberHexes ?? []) members.add(member);
      }
      msg = { ...msg, groupMemberHexes: [...members] };
    }
    const senderHex = msg.senderId;

    const tier = authorize(msg);
    if (tier === "drop") {
      // Not allowed to command us, but may still be someone we can LISTEN to:
      // another member of a group our principal already talks to us in.
      await observeGroupMessage(msg);
      return;
    }

    // DELETED BEFORE IT RAN: the sender deleted this message for everyone
    // while it waited in the queue. Run no turn for it.
    const deletedId =
      deletedInProcess(msg.senderId, ledgerIds(msg, alsoReceipt)) ||
      (await deletedIdOf(msg.senderId, ledgerIds(msg, alsoReceipt)));
    if (deletedId) {
      log.info("phantomchat: skipping a message its sender deleted", {
        persona: input.persona,
        sender: senderHex.slice(0, 12) + "…",
      });
      return;
    }

    // ===================== PROFILE RESOLUTION + BOT GATE =====================
    // Resolve the kind-0 profiles this decision needs: always the sender (for the
    // global bot-gate just below) and, for a group, every member (to auto-derive
    // the name roster). Lazy + cached, so a warm cache makes this a no-op. The
    // await only populates the cache — the per-group state mutation further down
    // stays a single synchronous (atomic) read-modify-write.
    const memberHexes = msg.groupId ? msg.groupMemberHexes ?? [] : [];
    await ensureProfiles([senderHex, ...memberHexes]);

    // GLOBAL cascade kill (option (a)): a bot NEVER replies to another bot — in a
    // group OR a 1:1 DM. A sender is a bot if its kind-0 carries the NIP-24 `bot`
    // flag (or it's a configured sibling / ourselves). Only humans drive
    // conversation, so a bot's own reply can't trigger another. Drop silently —
    // no receipt, no state change — exactly like a non-allowed sender.
    // TEAM GROUPS are the exception: there a phantom may wake another phantom
    // by @mentioning it, within PHANTOM_HANDOFF_BUDGET handoffs since a human
    // last spoke. Every handoff is counted, whoever it is for.
    const wokenByPhantom = phantomBatch !== undefined || await admitPhantomWake(msg);
    if (isBot(senderHex) && !wokenByPhantom) {
      // Never REPLY to a bot, but keep what it said as group context so a
      // later "Robbie, what do you think?" sees Kai's answer, not just the
      // question. Our own echo is skipped (it is already in our history).
      await observeGroupMessage(msg);
      log.info("phantomchat: ignoring message from a bot", {
        persona: input.persona,
        ...(msg.groupId ? { group: msg.groupId } : {}),
        sender: senderHex.slice(0, 12) + "…",
      });
      return;
    }

    // A human spoke in a team group: the phantoms get a fresh handoff budget.
    if (!wokenByPhantom && isTeamMember(msg)) handoffs.delete(msg.conversationId);

    // A group the owner is active in is an open thread for hold notices
    // (#768). DMs are not: notify already reached the owner's DM. Only the
    // OWNER's own activity opens one (invariant 87): a team member is trusted
    // tier too, but a teammate speaking must not open a hold thread.
    if (msg.groupId && tier === "trusted" && allowedSet.has(senderHex.toLowerCase())) {
      // Same member set the reply path builds: the group's members as the
      // rumor lists them, plus the sender (never in that list).
      const members = new Set<string>(memberHexes);
      members.add(senderHex.toLowerCase());
      holdGroups.set(msg.conversationId, { groupId: msg.groupId, members: [...members] });
      holdRelay.touch(msg.conversationId);
    }

    // ===================== GROUP ADDRESSING GATE =====================
    // Only for group messages, and only when this bot shares the group with at
    // least one OTHER bot. Decide — from the shared human message stream —
    // whether THIS bot should reply, mirroring core/engine.ts. Runs BEFORE the
    // (paid) voice/media pipeline so a message aimed at another bot costs no STT.
    // The read-modify-write of the per-group state below is await-free, so it's
    // atomic against other peers' interleaved turns (JS single thread).
    let groupContext: string | undefined;
    if (msg.groupId) {
      // Auto-derived roster: our own name + configured siblings + the display
      // names of every member resolved as a bot. The gate engages ONLY when
      // another bot is actually present — a lone bot in a group answers
      // everything (Telegram single-bot behaviour), so this can't make an
      // existing single-bot deployment go mute.
      if (otherBotIn(memberHexes)) {
        const roster = buildRoster(memberHexes);
        const state =
          groupChats.get(msg.conversationId) ?? { lastAddressed: [], buffer: [] };
        // Route on the message text. A bare media message (e.g. a group voice
        // note) has empty text, so it continues the current thread rather than
        // re-addressing — same as Telegram routing on text/caption only.
        const matchText = msg.text ?? "";
        const matched = matchPersonaNames(matchText, roster);
        // A phantom's @mention already decided (above) that this bot answers,
        // and it must not move the thread away from whoever the humans
        // addressed last.
        const decision = wokenByPhantom
          ? { reply: true, nextLastAddressed: state.lastAddressed }
          : decideGroupReply({
              self: selfName,
              matched,
              lastAddressed: state.lastAddressed,
            });
        state.lastAddressed = decision.nextLastAddressed;

        // What to keep in the rolling buffer for context catch-up. Text keeps its
        // words; a media message keeps a short label so the thread stays coherent.
        const bufText = groupBufferText(msg);
        const fromLabel = senderLabel(senderHex, msg.conversationId);

        if (!decision.reply) {
          const entry =
            bufText.length > 0 && !deletedInProcess(senderHex, ledgerIds(msg, alsoReceipt))
              ? quietEntry(msg, fromLabel, bufText)
              : undefined;
          if (entry) state.buffer.push(entry);
          while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
          groupChats.set(msg.conversationId, state);
          log.info("phantomchat: group message not for this bot — staying quiet", {
            persona: input.persona,
            group: msg.groupId,
            matched,
            lastAddressed: state.lastAddressed,
          });
          // After the await-free state update above: the ledger write awaits.
          if (entry) await recordContextLedger(msg, entry);
          return;
        }

        // We're replying: hand the harness the messages we observed but stayed
        // quiet through as a context preamble, then mark the buffer delivered.
        // A delete can land BEFORE its quiet message reached the buffer (the
        // quiet paths await first), so dropDeletedFromBuffers found nothing
        // then: drop it here, synchronously, before the model sees the line.
        state.buffer = state.buffer.filter(
          (e) => !(e.sender && e.ids && deletedInProcess(e.sender, e.ids)),
        );
        const undelivered = state.buffer.filter((e) => !e.delivered);
        groupContext = formatGroupContext(undelivered) || undefined;
        for (const e of undelivered) {
          if (e.sender && e.ids) contextCarried.push({ sender: e.sender, ids: e.ids });
        }
        for (const e of state.buffer) e.delivered = true;
        if (bufText.length > 0) {
          state.buffer.push({ from: fromLabel, text: bufText, delivered: true });
        }
        while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
        groupChats.set(msg.conversationId, state);
      } else if (!wokenByPhantom) {
        // A lone phantom answers everything, so it IS who the humans are
        // talking to. Record that: when a second phantom joins later (a
        // reviewer pulled into a session), a follow-up that names nobody keeps
        // coming here instead of reaching no one. The newcomer starts with no
        // thread, so it stays quiet until someone names it.
        const state =
          groupChats.get(msg.conversationId) ?? { lastAddressed: [], buffer: [] };
        state.lastAddressed = [selfName];
        groupChats.set(msg.conversationId, state);
      }
    }

    // ===================== DELIVERY RECEIPT =====================
    // The sender just passed the auth gate, so acknowledging receipt to them is
    // safe (we never receipt a dropped stranger — that path returned above). A
    // NIP-17 delivery receipt lights the remote's second tick AND, crucially,
    // tells its always-on retry layer the message landed so it stops re-sending
    // — closing the "first message ghosts, second works" loop. DM only: group
    // delivery is tracked per-member on the client via a separate mechanism.
    // Fire-and-forget BEFORE the (possibly slow) turn so the tick is prompt.
    //
    // `alsoReceipt` carries the ids of messages the coalescer ABSORBED into this
    // one (a held attachment whose only trace on the merged message is its
    // media). They belong to the same sender and the same gate, so they are
    // acknowledged here rather than lost — an unacked file is one the remote's
    // retry layer keeps re-publishing.
    if (!msg.groupId) {
      const receiptIds = new Set<string>();
      if (msg.messageId) receiptIds.add(msg.messageId);
      for (const id of alsoReceipt ?? []) receiptIds.add(id);
      for (const id of receiptIds) {
        void transport.sendDeliveryReceipt(senderHex, id);
      }
    }

    // Route a short user-facing notice to the SAME place a reply would go: into
    // the group when the message arrived via a group (reconstructing the member
    // set exactly like the reply path), else a 1:1 DM. Without this, a group
    // voice/media failure (STT unavailable/failed/errored) would surface
    // privately to the sender instead of in the group conversation.
    const sendNotice = (text: string): Promise<void> => {
      if (msg.groupId) {
        return transport.sendGroupMessage(msg.groupId, recipientsFor(msg), text);
      }
      return transport.sendMessage(senderHex, text);
    };

    // ===================== VOICE / MEDIA → TEXT =====================
    // A voice note arrives as an encrypted Blossom file (msg.media) with an
    // empty text body. Fetch + AES-256-GCM decrypt + transcribe so the turn
    // reasons over the words — mirroring the Telegram voice→STT path
    // (core/engine.processChatMessage). Done AFTER the auth gate so we never
    // spend a paid STT call (or de-stealth) on a dropped stranger. Other media
    // kinds carry no transcript yet, so the turn sees a short marker.
    let userMessage = msg.text;
    let savedAttachmentPath: string | undefined;
    if (msg.media) {
      const m = msg.media;
      if (m.kind === "voice") {
        const stt = await sttSupport(input.config);
        if (!stt.ok) {
          log.warn("phantomchat: voice note but STT unavailable", {
            persona: input.persona,
            reason: stt.reason,
          });
          await sendNotice(voiceUnavailableMessage(stt)).catch(() => {});
          return;
        }
        try {
          const r = await withTimeout(
            (async () => {
              const audio = await fetchAndDecryptBlossom(m.url, m.keyHex, m.ivHex, {
                expectedSha256Hex: m.sha256,
                mirrors: m.servers,
                signal: input.signal,
              });
              return transcribe(input.config, audio, m.mimeType);
            })(),
            input.config.voice.sttTimeoutMs ?? DEFAULT_STT_TIMEOUT_MS,
          );
          if (!r.ok) {
            log.error("phantomchat: STT failed", {
              persona: input.persona,
              error: r.error,
            });
            await sendNotice(
              "🎙️ I couldn’t make out that voice note — the audio may be unclear or too quiet. Please try again, or type your message.",
            ).catch(() => {});
            return;
          }
          userMessage = r.text;
          log.info("phantomchat: STT ok", {
            persona: input.persona,
            transcriptChars: r.text.length,
          });
        } catch (e) {
          log.error("phantomchat: voice pipeline error", {
            persona: input.persona,
            error: (e as Error).message,
          });
          await sendNotice(
            "⚠️ Something went wrong processing that voice note. Please try again in a moment, or type your message.",
          ).catch(() => {});
          return;
        }
      } else {
        // image / video / file: fetch + AES-GCM decrypt + save to the per-chat
        // inbox, then hand the harness "[attached: <abs-path>]" so it can read
        // the file — mirrors the Telegram attachment path
        // (core/engine.processChatMessage). The harness decides what to do.
        const caption = msg.text?.trim() ? msg.text + "\n\n" : "";
        if (m.size !== undefined && m.size > MAX_ATTACHMENT_BYTES) {
          log.warn("phantomchat: attachment over cap — not downloading", {
            persona: input.persona,
            kind: m.kind,
            size: m.size,
          });
          userMessage = `${caption}[sent a ${m.kind} (~${Math.round(m.size / 1024 / 1024)} MB) — too large to fetch]`;
        } else {
          const convId = `phantomchat-${msg.groupId ? `group-${msg.groupId}` : senderHex}`;
          try {
            const data = await withTimeout(
              fetchAndDecryptBlossom(m.url, m.keyHex, m.ivHex, {
                expectedSha256Hex: m.sha256,
                mirrors: m.servers,
                signal: input.signal,
              }),
              input.config.voice.sttTimeoutMs ?? DEFAULT_STT_TIMEOUT_MS,
            );
            const dir = inboxDir(convId);
            await mkdir(dir, { recursive: true });
            const path = join(dir, `${m.sha256.slice(0, 16)}.${extForMime(m.mimeType, m.kind)}`);
            await writeFile(path, data);
            savedAttachmentPath = path;
            log.info("phantomchat: attachment saved", {
              persona: input.persona,
              kind: m.kind,
              path,
              bytes: data.byteLength,
            });
            userMessage = `${caption}[attached: ${path}]`;
          } catch (e) {
            log.error("phantomchat: attachment download failed", {
              persona: input.persona,
              kind: m.kind,
              error: (e as Error).message,
            });
            userMessage = caption
              ? msg.text!
              : `[sent a ${m.kind}, but it couldn’t be downloaded]`;
          }
        }
      }
    }

    // A card button press / form submit: show the model the structured values
    // alongside the readable text. Same tier as the sender typing it.
    if (msg.cardAction) userMessage = renderCardActionMessage(userMessage, msg.cardAction);
    // The final block for this message (transcript, caption + attachment line,
    // card values). It sits in the persisted turn verbatim, as whole lines after
    // whatever context is prefixed below, so a later delete can find and redact
    // it. Written before the turn runs: a delete that lands mid-turn finds the
    // row and is re-applied when `handle` returns.
    await recordLedger(msg, ledgerIds(msg, alsoReceipt), userMessage, "turn", savedAttachmentPath);

    // Group catch-up context goes at the very TOP of the turn input so the
    // harness reads the room (messages this bot saw but stayed quiet through)
    // before the specific message it's answering. Mirrors core/engine.ts.
    // TEAM GROUP: say who is speaking when it is not the principal, so the
    // turn knows a teammate (human or phantom) asked, and how a handoff works.
    if (msg.groupId && tier === "trusted" && !allowedSet.has(senderHex.toLowerCase())) {
      const who = isBot(senderHex) ? "phantom" : "human";
      userMessage =
        `[From ${sanitizeEnvelopeField(senderLabel(senderHex, msg.conversationId))}, a ${who} member of this team group (not your principal). ` +
        `An @mention of a phantom in your reply wakes it; use one only to hand off actionable work, once in your final answer. Acknowledgments and sign-offs need no reply.]\n\n` +
        userMessage;
    }

    if (phantomBatch?.length) {
      const state = groupChats.get(msg.conversationId);
      for (const { msg: extra, chatter } of phantomBatch) {
        const label = sanitizeEnvelopeField(senderLabel(extra.senderId, extra.conversationId));
        const text = chatter ? groupBufferText(extra) : extra.text;
        userMessage += chatter
          ? `\n\n[${label}, a phantom member of this team group, also said without mentioning you. Context: it may be part of a handoff around it.]\n\n${text}`
          : `\n\n[From ${label}, a phantom member of this team group (not your principal).]\n\n${text}`;
        state?.buffer.push({ from: senderLabel(extra.senderId, extra.conversationId), text, delivered: true });
      }
      if (state) while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
      userMessage = "[Queued phantom handoffs, oldest first. Act on the current state: a later message may settle an earlier one. Preserve every distinct request.]\n\n" + userMessage;
    }

    if (groupContext) {
      userMessage =
        userMessage.length > 0
          ? `${groupContext}\n\n${userMessage}`
          : groupContext;
    }

    // RELAY tier: the text carries a PhantomBridge attribution header naming the
    // far-side network / room / speaker. Re-render it from sanitised fields (see
    // relayEnvelope.ts) so attacker-controlled bytes can't fake prompt structure;
    // a message without a valid header passes through unchanged.
    if (tier === "relay") userMessage = renderRelayMessage(userMessage);

    // A sender that PASSES the allowlist is a trusted principal — exactly the
    // same trust grant Telegram's allowlisted users get. This selects the
    // trusted SECURITY_PERIMETER prompt block and skips the threat screen.
    // A RELAY sender does not get that grant: it runs untrusted and is screened.
    //
    // The conversation key threads the turn. A GROUP message is keyed by the
    // group (so HQ has its own memory/turn-ordering thread, distinct from the
    // sender's 1:1 DM with the bot); a plain DM keys on the sender hex. The
    // channel already set msg.conversationId to `group:<id>` for group messages,
    // so we reuse it — falling back to the sender hex for DMs (whose
    // conversationId equals senderHex).
    const conversationKey = msg.groupId
      ? `phantomchat:group:${msg.groupId}`
      : `phantomchat:${senderHex}`;

    const streaming =
      input.config.telegramStreaming ?? DEFAULT_TELEGRAM_STREAMING;
    const segmenterOptions = segmenterOptionsFor(streaming);
    // Streaming accumulators — mirror core/engine.ts so the PWA gets the same
    // progressive bubbles Telegram does. `streamedReply` is the running sum of
    // text chunks; `consumedReplyChars` is the prefix already delivered as a
    // final bubble OR classified as progress narration and dropped from the
    // answer; the narration controller (core/streaming.ts) coalesces classified
    // narration and flushes it on a clock; `finalSegmenter` is the
    // markdown-aware live splitter.
    let streamedReply = "";
    let consumedReplyChars = 0;
    // streamedReply.length at each tool boundary, so a voice-out turn speaks
    // only the answer and not the pre-tool narration (resolveSpokenReply).
    const toolBoundaries: number[] = [];
    let finalSegmenter = new StreamSegmenter(segmenterOptions);
    let finalCandidateText = "";
    let finalCandidateSentChars = 0;
    // The latched hold decision for the text segment in progress (issue #830);
    // undefined means "not decided yet". See holdForSegment below.
    let holdSegment: boolean | undefined;
    let finalReply: string | undefined;
    let silentReply = false;
    let requestedReplyMode: ReplyModeRequest | undefined;
    // Set when the turn fails — either an `error` chunk from the harness chain
    // or a throw out of the stream. NEVER shown raw; it drives the recovery
    // reply below, exactly as in core/engine.ts. Before this existed a failed
    // turn logged a warning and returned silently, leaving the user staring at
    // a pre-tool narration line ("checking your calendar…") that never resolved.
    let errored: string | undefined;
    // FINAL bubbles actually published this turn. Gates the orphaned-sign-off
    // suppression in sendBubble: no final bubble out yet means the fragment IS
    // the reply, so it must still send. Narration is deliberately NOT counted
    // here — see the comment in sendBubble.
    let finalBubblesSent = 0;
    // NARRATION bubbles actually published this turn. Together with
    // finalBubblesSent this is the only honest answer to "has text already
    // reached the user?" — the question the post-turn voice guard asks.
    // `consumedReplyChars` cannot answer it: a tool boundary consumes the
    // pre-tool text whether or not any bubble went out, and on a voice-out turn
    // none does (text streaming is off), so gating on it turned every
    // voice-in turn that narrated before a tool into a text reply.
    let narrationBubblesSent = 0;

    // Reply-modality routing (mirrors core/engine.ts). Default: mirror the
    // input — a voice note in → a voice note back, text in → text out. An
    // override set via `phantombot reply-mode text|voice` (10-min idle TTL,
    // keyed on conversationKey) wins, in a group as in a DM. TTS must be
    // configured.
    const inputWasVoice = msg.media?.kind === "voice";
    let modalityOverride: ReplyMode | undefined = await touchReplyModeOverride({
      persona: input.persona,
      conversation: conversationKey,
      ttlMs: DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
    });
    // Resolved once per turn: the TTS key is now an async persona-vault read
    // and the provider config cannot change mid-turn, but the closure below is
    // re-evaluated on every reply-mode override and must stay synchronous.
    const ttsAvailable = await ttsSupported(input.config);
    const resolveWillReplyWithVoice = (
      override: ReplyMode | undefined,
    ): boolean => {
      const wantsVoice =
        override === "voice"
          ? true
          : override === "text"
            ? false
            : inputWasVoice;
      return wantsVoice && ttsAvailable;
    };
    let willReplyWithVoice = resolveWillReplyWithVoice(modalityOverride);
    // THE CARD GATE (src/channels/openui.ts), decided once per turn: a trusted text reply,
    // and every human in the conversation (the sender, and in a group every
    // human member) last wrote from an app that can draw cards. Otherwise the
    // phantom is not told about cards, and any card it writes anyway is
    // stripped to its summary before sending.
    const cardsAllowed =
      tier === "trusted" &&
      !willReplyWithVoice &&
      cardCaps.allCan(
        msg.conversationId,
        [...new Set([msg.senderId.toLowerCase(), ...(msg.groupId ? recipientsFor(msg) : [])])]
          .filter((h) => !isBot(h)),
      );
    // THE ACTIVITY GATE (activity.ts), decided once per turn like the card
    // gate: a trusted, human-woken TEXT reply whose every human reader's app
    // draws the activity bubble. Then tool steps go to that bubble and the
    // model is told not to narrate; otherwise narration bubbles stay as they
    // were, so an older app never loses its progress.
    const humanReaders = (): string[] =>
      [...new Set([msg.senderId.toLowerCase(), ...(msg.groupId ? recipientsFor(msg) : [])])]
        .map((h) => h.toLowerCase())
        .filter((h) => !isBot(h) && h !== ourHex);
    const activityOn =
      tier === "trusted" &&
      !willReplyWithVoice &&
      !wokenByPhantom &&
      typeof transport.sendActivity === "function" &&
      activityCaps.allCan(msg.conversationId, humanReaders());
    const activity = activityOn
      ? new ActivityFeed(`${Date.now().toString(36)}-${crypto.randomUUID().slice(0, 8)}`)
      : undefined;
    let lastActivitySentAt = 0;
    // Send the feed's current state if anything changed (or it is the final
    // `done` event). Fire-and-forget at the call sites that must not wait;
    // sendActivity never throws.
    const flushActivity = async (done = false): Promise<void> => {
      if (!activity) return;
      // Unchanged state is still re-sent every ACTIVITY_KEEPALIVE_MS, so a
      // single long tool call does not outlive the app's live-stale TTL and
      // drop the bubble mid-turn.
      if (
        !shouldFlushActivity({
          done,
          empty: activity.isEmpty,
          dirty: activity.isDirty,
          msSinceLastSend: Date.now() - lastActivitySentAt,
        })
      ) {
        return;
      }
      lastActivitySentAt = Date.now();
      await transport.sendActivity?.(
        humanReaders(),
        JSON.stringify(activity.snapshot(done)),
        msg.groupId,
      );
    };
    // Typing indicator. The PWA shows three-dots on each
    // ephemeral kind-20001 event and auto-expires it after ~6s, so we refresh
    // every 2s for the whole turn. A plain interval (rather than per-chunk)
    // keeps the dots alive through long tool-call gaps where runTurn emits no
    // chunks at all. Best-effort: sendTyping never throws (see transport).
    //
    // Both the first tick and the interval are scheduled on the macrotask queue
    // (setTimeout 0 / setInterval) rather than called inline: a typing tick
    // signs a Nostr event (Schnorr), and doing that synchronously here would
    // delay the start of the turn itself. The indicator must never be on the
    // turn's critical path.
    // For a group message the dots must land in the GROUP chat (so the PWA
    // shows "Lena is typing…" in HQ, not in her DM). Same recipients the reply
    // path uses, so a member added mid-turn sees the dots too. For a DM the
    // tick p-tags the sender as before.
    const sendTypingTick = () =>
      msg.groupId
        ? void transport.sendGroupTyping(msg.groupId, recipientsFor(msg))
        : willReplyWithVoice
          ? void transport.sendRecording(senderHex)
          : void transport.sendTyping(senderHex);
    const sendTypingStop = () =>
      msg.groupId
        ? void transport.sendGroupTyping(msg.groupId, recipientsFor(msg), true)
        : void transport.sendTyping(senderHex, true);
    const firstTypingTick = setTimeout(sendTypingTick, 0);

    // Publish one chat bubble — a progress/narration line or a slice of the
    // final answer — routed to the group broadcast or the 1:1 DM exactly like
    // the final reply path, to the members current at send time. Best-effort: a
    // failed bubble is logged, not thrown, so one dropped progress line never
    // aborts the turn.
    const sendBubble = async (
      text: string,
      kind: "narration" | "final" = "final",
    ): Promise<boolean> => {
      // No card where it cannot be drawn: keep the summary, drop the fence.
      if (!cardsAllowed) text = stripOpenUiCards(text);
      if (text.trim().length === 0 || (kind === "narration" && wokenByPhantom && isSilenceToken(text))) return true;
      // A bubble with no letters or digits ("⚡", "👍") is a sign-off, not an
      // answer. It reaches here as the streamed leftover: the splitter cut the
      // real bubble at a sentence boundary and PUBLISHED it, so there is
      // nothing left to merge into — suppress it instead. This matters most
      // here: the newest event drives the push notification, so an orphaned
      // emoji becomes a notification reading "max: ⚡" with the real answer
      // buried above it.
      //
      // Gate on FINAL bubbles only. Narration is not an answer, so it must
      // never license suppressing one: if the model's whole reply is "👍",
      // that emoji IS the answer and has to ship even though narration
      // already went out — otherwise the push notification becomes the
      // narration and the confirmation never arrives.
      if (!hasTextSubstance(text) && finalBubblesSent > 0) return true;
      try {
        if (msg.groupId) {
          const recipients = recipientsFor(msg);
          await transport.sendGroupMessage(
            msg.groupId,
            recipients,
            text,
          );
          // Our own handoff: the channel skips our live self-copy, so count it
          // here, the same way every other phantom counts it on arrival.
          if (
            teamRosters.has(msg.conversationId) &&
            isHandoff(text, ourHex, recipients)
          ) {
            countHandoff(msg.conversationId);
          }
        } else {
          // transport.sendMessage NIP-17-wraps the plaintext to `senderHex`
          // and publishes both wraps. conversationId === recipient hex pubkey.
          await transport.sendMessage(senderHex, text);
        }
        if (kind === "narration") narrationBubblesSent++;
        if (kind === "final") finalBubblesSent++;
        return true;
      } catch (e) {
        log.warn("phantomchat: bubble send failed", {
          error: (e as Error).message,
          sender: senderHex.slice(0, 12) + "…",
        });
        // Not settled: the publish failed, so this text is still undelivered.
        return false;
      }
    };

    // A handoff must arrive WHOLE: mentions are read per message, so a reply
    // split into bubbles wakes the teammate with only the bubble that holds the
    // @name, and the request itself lands as background (#817).
    const isWholeHandoff = (text: string): boolean =>
      teamRosters.has(msg.conversationId) &&
      isHandoff(text, ourHex, recipientsFor(msg)) &&
      Buffer.byteLength(text) <= MAX_WHOLE_HANDOFF_BYTES;
    // Mentions usually come last, so a reply that could be a handoff is held
    // until its text is complete instead of streaming. (A phantom-woken turn
    // never streams its final text, see below.) Evaluated at send time: a
    // teammate added mid-turn makes this a handoff now even though the group
    // had no other bot when the turn began (#829).
    //
    // With the activity bubble on, EVERY segment is held: text before a tool
    // belongs in the bubble, and only the tool boundary (or the end of the
    // reply) tells narration from answer. The answer then lands whole, as soon
    // as the model finishes it (deliverCompletedReply), instead of sentence by
    // sentence; the live bubble covers the wait.
    const holdFinal = (): boolean =>
      activityOn ||
      (teamRosters.has(msg.conversationId) &&
        recipientsFor(msg).some((h) => isBot(h)));
    // Everyone a voice reply's @mention could wake EXCEPT the person it
    // answers (and us): members' profile names plus the configured persona
    // roster, read at send time. A mention of any of them is a handoff, and
    // must go out as text (splitSpokenHandoff).
    const voiceHandoffNames = (): string[] => {
      const nameOf = (hex: string): string | undefined => {
        const meta = profileCache.get(hex.toLowerCase());
        return meta?.name || meta?.display_name || undefined;
      };
      const exclude = new Set(
        [selfName, nameOf(msg.senderId)]
          .filter((n): n is string => !!n)
          .map((n) => n.toLowerCase()),
      );
      const names = [...configRosterNames];
      for (const hex of recipientsFor(msg)) {
        const h = hex.toLowerCase();
        if (h === ourHex || h === msg.senderId.toLowerCase()) continue;
        const n = nameOf(h);
        if (n) names.push(n);
      }
      return names.filter((n) => !exclude.has(n.toLowerCase()));
    };

    // The hold decision for the segment in progress, LATCHED (issue #830). A
    // membership control arrives asynchronously, so re-reading holdFinal() on
    // every chunk lets the decision flip partway through one segment — but the
    // accumulators (finalCandidateText / finalCandidateSentChars) only work if
    // the decision holds between tool boundaries. A flip then duplicates
    // (false→true: the boundary re-sends text already on the wire) or strands
    // text (true→false: the held prefix never reaches the streamer, and the
    // consumed count drifts). So: decide once per segment, and allow only the
    // one safe late change — turning the hold ON while nothing of this segment
    // has gone out yet. After that the segment streams to its end; the hold
    // applies to whatever has NOT been sent, never to a rewind.
    const holdForSegment = (): boolean => {
      holdSegment ??= holdFinal();
      if (!holdSegment && finalCandidateSentChars === 0 && holdFinal()) {
        holdSegment = true;
        // The splitter may already hold an UNSENT partial line: while the hold
        // was OFF we pushed chunks through it, and one with no sentence
        // boundary is buffered without emitting, so finalCandidateSentChars is
        // still 0. Re-feeding finalCandidateText from zero into that stale
        // buffer would emit the line twice ("I'll check theI'll check the…").
        // Nothing has been sent, so dropping the buffer loses nothing: the
        // boundary re-pushes the full text into a clean splitter (#830).
        finalSegmenter = new StreamSegmenter(segmenterOptions);
      }
      return holdSegment;
    };

    // /chattiness gate: does this conversation want interim progress bubbles?
    // Per-conversation override wins; absent, the config default decides.
    // Suppresses ONLY narration — the final reply is untouched.
    //
    // NOTE(dedup): the shared pieces of this loop (segmenter options, the
    // narration buffer/flush controller, the streamed-suffix reconciliation)
    // live in core/streaming.ts and are used by both this file and
    // src/channels/core/engine.ts. The surrounding orchestration is still
    // mirrored on purpose — the two channels diverge in transport addressing
    // (group vs 1:1 routing) and Telegram's failure-handling; see issue #245
    // (Tier B, not planned).
    const narrationEnabled = await resolveNarrationEnabled({
      persona: input.persona,
      conversation: conversationKey,
      configDefault: input.config.chattiness ?? DEFAULT_CHATTINESS,
    });

    // Coalesce progress narration and flush it on a clock (see core/streaming.ts),
    // not on every tool boundary. Driven by both the typing interval below and
    // the chunk boundaries in the loop. No `suppress` here: on a voice-out turn
    // the text loop below never feeds this controller.
    const narration = createNarrationController({
      streaming,
      enabled: narrationEnabled,
      send: async (text) => {
        await sendBubble(text, "narration");
      },
    });

    // Markdown-aware splitter: emit only completed sentence/block boundaries as
    // bubbles; partial text stays buffered until it is.
    const streamSegments = async (text: string): Promise<void> => {
      const { segments } = finalSegmenter.push(text);
      for (const segment of segments) {
        await sendBubble(segment);
        consumedReplyChars += segment.length;
        finalCandidateSentChars += segment.length;
        if (streaming.bubbleDelayMs > 0) {
          await sleep(streaming.bubbleDelayMs);
        }
      }
    };

    const resetFinalCandidate = (): void => {
      finalSegmenter = new StreamSegmenter(segmenterOptions);
      finalCandidateText = "";
      finalCandidateSentChars = 0;
      holdSegment = undefined;
    };

    // The whole reply so far went out before the harness exited. Any later
    // text or tool call clears it.
    let replyDelivered = false;

    // Refresh the typing dots every 2s AND flush any pending narration, so a
    // long tool run (during which runTurn emits no chunks) still surfaces the
    // "working on…" line buffered before the tool started.
    const typingTimer = setInterval(() => {
      // The answer is out; do not bring the dots or the live bubble back.
      if (replyDelivered) return;
      sendTypingTick();
      void narration.flush();
      void flushActivity();
    }, 2000);

    // Register this turn so a /stop or /reset slash command can abort it and
    // /status can read its elapsed time + latest progress note. The turn aborts
    // on EITHER the server's shutdown signal OR this per-turn controller (which
    // /stop fires). Keyed by conversationId, exactly the key the slash path
    // looks up.
    // Name, members and changes of this team group, for this turn only.
    const channelDetail = msg.groupId && tier === "trusted"
      ? await takeGroupDetail(msg.conversationId)
      : undefined;
    const controller = new AbortController();
    const turnHandle: ActiveTurnHandle = {
      controller,
      startTime: Date.now(),
    };
    activeTurns.set(msg.conversationId, turnHandle);
    const turnSignal = input.signal
      ? AbortSignal.any([input.signal, controller.signal])
      : controller.signal;
    // Set when the turn failed: the recovery reply that REPLACES the answer.
    let recoveryText: string | undefined;

    // A text reply, routed like any final answer: a whole handoff in one
    // bubble, anything else split. Returns how many chars of `text` actually
    // reached the wire — the successfully published prefix, stopping at the
    // first failed segment so the unsent tail can be retried later (#1132
    // review: a mixed-success publish is not a delivered answer).
    const sendTextReply = async (text: string): Promise<number> => {
      if (text.trim().length === 0) return 0;
      let delivered = 0;
      if (isWholeHandoff(text)) {
        if (await sendBubble(text.trim())) delivered = text.length;
      } else {
        const finalSegments = splitIntoSegments(text, segmenterOptions);
        for (let i = 0; i < finalSegments.length; i++) {
          const settled = await sendBubble(finalSegments[i]!);
          if (!settled) break;
          delivered += finalSegments[i]!.length;
          if (i < finalSegments.length - 1 && streaming.bubbleDelayMs > 0) {
            await sleep(streaming.bubbleDelayMs);
          }
        }
      }
      // A team group holds the final text until here, so this is the answer
      // itself. An @name that matches nobody fails silently: say so in the group
      // (the human can act now) and to our own next turn there.
      if (holdFinal() && !recoveryText) {
        const members = teamMembers(msg.conversationId) ?? [];
        const vain = unmatchedMentions(text, members);
        if (vain.length > 0) {
          unmatched.set(msg.conversationId, vain);
          log.warn("phantomchat: mention matches no group member", {
            persona: input.persona, group: msg.groupId, names: vain,
          });
          await transport
            .sendGroupMessage(msg.groupId!, recipientsFor(msg), unmatchedNotice(vain, members))
            .catch((e: unknown) =>
              log.warn("phantomchat: mention notice failed", { error: (e as Error).message }),
            );
        }
      }
      return delivered;
    };

    // The model finished its reply, but `done` only comes once the subprocess
    // has exited (~0.5s on claude). Send what is still held now; `done` then
    // finds nothing left to send. A phantom-woken turn waits for `done`, which
    // carries the SILENT verdict, and so does a reply that will be spoken.
    const deliverCompletedReply = async (): Promise<void> => {
      if (wokenByPhantom || willReplyWithVoice || controller.signal.aborted) return;
      const pending = finalCandidateText.slice(finalCandidateSentChars);
      if (pending.trim().length === 0) return;
      // The model may have switched this reply to voice mid-turn.
      const override = await getReplyModeOverride({
        persona: input.persona,
        conversation: conversationKey,
        ttlMs: DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
      });
      if (
        resolveWillReplyWithVoice(override) &&
        narrationBubblesSent === 0 &&
        finalBubblesSent === 0
      ) {
        return;
      }
      const sentBefore = finalBubblesSent;
      // Collapse the activity bubble first, like the end of the turn does.
      void flushActivity(true);
      const delivered = await sendTextReply(pending);
      // A publish that failed partway is NOT a delivery: keep the candidate
      // and advance the marks past only what landed, so `done` (or a later
      // replyComplete heartbeat) retries exactly the segment(s) that never
      // reached the wire (#1132 review: the old finalBubblesSent count
      // treated a mixed-success publish as delivered and lost the failed
      // segment, suppressing recovery).
      if (delivered < pending.length) {
        if (delivered > 0) {
          finalCandidateSentChars += delivered;
          // Keep the post-loop suffix in sync too, but only while the
          // candidate still aligns with streamedReply at the consumed offset —
          // a reformatted harness reply falls back to done resending the
          // whole answer (duplication over loss, the file's stated
          // preference).
          if (
            streamedReply
              .slice(consumedReplyChars)
              .startsWith(finalCandidateText.slice(0, delivered))
          ) {
            consumedReplyChars += delivered;
          }
        }
        return;
      }
      // Nothing went out (every publish failed): leave it for `done` to retry.
      if (finalBubblesSent === sentBefore) return;
      consumedReplyChars = streamedReply.length;
      resetFinalCandidate();
      replyDelivered = true;
      sendTypingStop();
    };

    try {
      for await (const chunk of runTurn({
        persona: input.persona,
        conversation: conversationKey,
        userMessage,
        channelDetail,
        explicitSilence: wokenByPhantom,
        agentDir: input.agentDir,
        // Interactive surface: the owner asks for work on repos all over their
        // home dir, so home stays the cwd. Explicit since #387 removed the
        // silent homedir() default in runTurn.
        workingDir: homedir(),
        harnesses,
        memory: input.memory,
        idleTimeoutMs: input.config.harnessIdleTimeoutMs,
        hardTimeoutMs: input.config.harnessHardTimeoutMs,
        softTimeoutMs: input.config.harnessSoftTimeoutMs,
        nudgeCap: input.config.harnessNudgeCap,
        toolTimeoutMs: input.config.harnessToolTimeoutMs,
        thinkingTimeoutMs: input.config.harnessThinkingTimeoutMs,
        startupTimeoutMs: input.config.harnessStartupTimeoutMs,
        promptCache: input.config.promptCache,
        signal: turnSignal,
        // The trust grant — see the auth gate above. False for a relay bridge,
        // which selects the UNTRUSTED perimeter block and arms the screen below.
        trusted: tier === "trusted",
        // Audience: a group reply is broadcast to every member, so
        // persona-private state (pending digests) must neither be injected
        // nor consumed here — it stays pending for the principal's next DM.
        // A RELAY reply is broadcast too: it goes back out to a room full of
        // people on another network, so it is `shared` even in a 1:1 DM with
        // the bridge. The bridge's own DM is a pipe, not a private channel.
        replyAudience: msg.groupId || tier === "relay" ? "shared" : "private",
        // Trusted turns never screen; this is what actually screens a RELAY
        // turn and an OPEN-bot turn (empty allowlist, TOFU off: answered but
        // untrusted, matching Telegram's empty-allowlist semantics).
        screen:
          input.screen ??
          makeScreener(
            input.config,
            input.persona,
            conversationKey,
            harnesses,
            input.memory,
          ),
        retrieve: makeRetriever(
          input.config,
          input.persona,
          input.agentDir,
          conversationKey,
        ),
        indexTurns: makeTurnIndexer(
          input.config,
          input.persona,
          conversationKey,
          input.memory,
        ),
        // Durable facts — READ half (pure SQL pull, no model call) + WRITE
        // half (extract-at-cliff, out of band on the primary harness).
        pullFacts: makeDurableFactPuller(
          input.config,
          input.persona,
          conversationKey,
          input.memory,
        ),
        extractFacts: makeFactExtractor(
          input.config,
          input.persona,
          conversationKey,
          input.memory,
          harnesses,
          input.agentDir,
        ),
        // Reuse Telegram's short-reply / plan-then-confirm guidance — the user
        // is on a phone-style chat client here too. Stack the voice overlay
        // (short, no-markdown, TTS-friendly) when this reply will be spoken.
        systemPromptSuffix: [
          wokenByPhantom
            ? "# Phantom team handoff\n\nIf this message contains no new request, evidence requiring action, or unresolved decision, reply with exactly SILENT as your final text, including after tool calls. Do not acknowledge acknowledgments, announce standing down, or narrate a decision to stay silent. Empty or whitespace replies are failures and will be retried. Never narrate the SILENT token. Reply only when you have substantive work or information to contribute; use @mentions only for actionable handoffs."
            : undefined,
          willReplyWithVoice
            ? `${CHAT_REPLY_INSTRUCTION}\n\n${VOICE_REPLY_INSTRUCTION}`
            : CHAT_REPLY_INSTRUCTION,
          // How PhantomChat works (invariant 90). Trusted only: a relay turn
          // is not a team, and its rules would mislead it.
          tier === "trusted" ? PHANTOMCHAT_INSTRUCTION : undefined,
          tier === "trusted" && msg.groupId ? PHANTOMCHAT_TEAM_INSTRUCTION : undefined,
          // Cards only when every reader's app can draw them (the card gate).
          cardsAllowed ? PHANTOMCHAT_CARDS_INSTRUCTION : undefined,
          // The activity bubble replaces narration (the activity gate).
          activityOn ? ACTIVITY_INSTRUCTION : undefined,
        ]
          .filter(Boolean)
          .join("\n\n"),
        // Pre-tool narration ON for text-out: the user sees streamed bubbles,
        // so a "checking your calendar…" line usefully fills the silence. OFF
        // for voice-out: the reply is synthesized once at the end, so narration
        // would only lengthen the spoken output.
        //
        // OFF too when the activity bubble is on: the runtime shows each tool
        // step itself, so the narration prompt would only cost tokens.
        toolNarration: !willReplyWithVoice && !activityOn,
      })) {
        if (chunk.type === "text") {
          // The model is writing its reply: any tool it called has finished,
          // so a quick one is not revealed later by the 3s activity gate.
          activity?.toolDone();
          streamedReply += chunk.text;
          replyDelivered = false;
          // Voice-out: don't stream text bubbles — the whole reply is
          // synthesized once at the end. Just keep accumulating streamedReply.
          if (!willReplyWithVoice && !wokenByPhantom) {
            finalCandidateText += chunk.text;
            if (!holdForSegment()) await streamSegments(chunk.text);
          }
        }
        if (chunk.type === "heartbeat") {
          // Tool completed or model is thinking — a chance to surface narration.
          await narration.flush();
          if (chunk.replyComplete) await deliverCompletedReply();
        }
        if (chunk.type === "progress") {
          // Surface the latest progress note on the turn handle so /status can
          // show "running: <tool>" in real time.
          turnHandle.lastProgressNote = chunk.note.slice(0, 500);
          // Only a progress chunk that CARRIES a tool is a tool call (#688).
          // Tool-less `progress` (raw non-JSON stdout lines from the runner)
          // is liveness: as a boundary it would split the answer and drop
          // the text before it from the spoken reply. Twin of core/engine.ts.
          if (chunk.tool) {
            replyDelivered = false;
            // Text held for a possible handoff is complete here: a handoff
            // goes out whole, anything else exactly as it would have streamed.
            if (!activity && holdForSegment() && finalCandidateText.trim().length > 0) {
              // Only the part not already streamed may move: the decision can
              // have turned ON mid-segment, and re-feeding the sent prefix is
              // exactly the duplication this latch exists to prevent (#830).
              const pending = finalCandidateText.slice(finalCandidateSentChars);
              if (finalCandidateSentChars === 0 && isWholeHandoff(finalCandidateText)) {
                await sendBubble(finalCandidateText.trim());
                finalCandidateSentChars = finalCandidateText.length;
              } else if (pending.trim().length > 0) {
                await streamSegments(pending);
              }
            }
            // A tool is about to run. Text emitted since the last boundary
            // that the splitter hasn't already sent as a final bubble is
            // progress narration ("checking your calendar…"): buffer it for
            // the timed flush, then consume it so it is not duplicated in
            // the final answer.
            const unsent = wokenByPhantom
              ? streamedReply.slice(toolBoundaries.at(-1) ?? 0)
              : finalCandidateText.slice(finalCandidateSentChars);
            if (unsent.trim().length > 0 && !(wokenByPhantom && isSilenceToken(unsent))) {
              // Activity bubble: pre-tool text (a "Decided:" line, or
              // narration the model wrote anyway) goes to the bubble, never
              // to a chat bubble.
              if (activity) activity.note(unsent);
              else narration.append(unsent);
            }
            activity?.tool(chunk.tool);
            consumedReplyChars = streamedReply.length;
            if (toolBoundaries.at(-1) !== streamedReply.length) {
              toolBoundaries.push(streamedReply.length);
            }
            resetFinalCandidate();
            await narration.flush();
            // Live, but no more than one event a second: a burst of cheap
            // reads lands as one update; the 2s timer sends the rest.
            if (Date.now() - lastActivitySentAt >= 1000) void flushActivity();
          }
        }
        if (chunk.type === "replay") {
          // Model-written reasoning after a quiet window: the tool phase is
          // over, so close the in-flight tool for the activity gate.
          activity?.toolDone();
          // Narration-decay liveness (issue #551): model-written reasoning
          // surfaced after a quiet window. A dedicated kind — it is NOT a
          // tool boundary, so no narration flush, no final-candidate reset;
          // and it never becomes a bubble (bubbles persist in the
          // conversation). It refreshes the typing dots and /status.
          turnHandle.lastProgressNote = chunk.note.slice(0, 500);
          sendTypingTick();
        }
        if (chunk.type === "done") {
          finalReply = chunk.finalText;
          silentReply = wokenByPhantom && chunk.meta?.silentReply === true;
          requestedReplyMode = normalizeReplyModeRequest(chunk.meta?.replyMode);
        }
        // The harness chain gave up. Telegram sets the same flag here; without
        // it phantomchat dropped the chunk and fell out of the loop as if the
        // turn had succeeded — no log line, no bubble, nothing.
        if (chunk.type === "error") errored = chunk.error;
      }
    } catch (e) {
      errored = (e as Error).message;
      log.warn("phantomchat: turn threw", {
        error: errored,
        sender: senderHex.slice(0, 12) + "…",
      });
    } finally {
      // Deregister the turn (only if we're still the registered one — a later
      // turn for this peer could have replaced us).
      if (activeTurns.get(msg.conversationId) === turnHandle) {
        activeTurns.delete(msg.conversationId);
      }
      // Stop the typing refresh whether the turn succeeded, errored, or the
      // early-return above fired, then publish an explicit STOP so the PWA
      // clears the dots AT ONCE instead of waiting out its 6s auto-expiry (the
      // "typing lingers after the answer" fix). Best-effort: never throws.
      clearTimeout(firstTypingTick);
      clearInterval(typingTimer);
      // Collapse the bubble to its summary. Before the typing STOP, so the
      // app never shows neither.
      if (!replyDelivered) {
        void flushActivity(true);
        sendTypingStop();
      }
    }

    // After live streaming, send only what the user hasn't seen yet. If the
    // consumed prefix matches the authoritative reply, send just the suffix; if
    // the harness reformatted (prefix mismatch), send the whole thing, accepting
    // some duplication over truncating. Mirrors core/engine.ts. Empty outText is
    // intentional silence — progress/final bubbles already delivered everything,
    // or the reply was genuinely empty (original behaviour: stay silent).
    //
    // sendBubble routes group-broadcast vs 1:1 DM exactly like the old single-
    // shot path did: a group reply goes to the members current at send time —
    // the inbound p-tags, plus the live roster when it changed mid-turn (#829)
    // — since the bridge holds no group DB, and sendGroupMessage adds our
    // self-wrap and defensively drops our own hex.
    //
    // If the turn was aborted (/stop or /reset), don't emit a trailing partial:
    // the command already sent its own confirmation and any streamed bubbles
    // stand on their own.
    if (controller.signal.aborted) {
      // Keep the user's message in history even though the turn never
      // finished (2026-09-16: a stopped "yes, apply it" vanished, so the next
      // reply asked for approval of a change that had already run).
      await persistInterruptedTurn({
        memory: input.memory,
        persona: input.persona,
        conversation: conversationKey,
        reason: abortReasonString(controller.signal.reason),
        userMessage,
        partialReply: streamedReply,
        trusted: tier === "trusted",
        channel: "phantomchat",
      });
      return;
    }

    if (silentReply && !errored) return;
    if (wokenByPhantom && !(finalReply ?? streamedReply).trim() && !errored) {
      errored = "phantom handoff completed without an explicit reply or SILENT";
    }

    // The turn failed. We never show the raw diagnostic — it is English-only
    // and reads like a crash — so re-prompt the chain ONCE for a short,
    // language-matched "hit a snag, mind trying again?" and deliver that as an
    // ordinary reply. If even recovery produces nothing, fall back to a fixed
    // marker rather than going quiet: silence here is the whole bug.
    if (errored && replyDelivered) {
      // The whole answer is already in the chat; only the subprocess's exit
      // went wrong. An apology under a finished answer would be false.
      log.warn("phantomchat: turn failed after its reply was delivered", {
        conversation: conversationKey,
        error: errored,
      });
    } else if (errored) {
      log.error("phantomchat: turn failed; generating recovery reply", {
        conversation: conversationKey,
        error: errored,
      });
      // Recovery re-prompts the harness chain and can run for up to its hard
      // cap (~60s). The `finally` above has already published the explicit
      // typing-STOP, so without re-arming the dots the user watches a dead
      // chat for a minute and then a bubble appears from nowhere. Re-pulse
      // for the recovery turn only, and stop again when it lands.
      const recoveryFirstTick = setTimeout(sendTypingTick, 0);
      const recoveryTypingTimer = setInterval(sendTypingTick, 2000);
      try {
        recoveryText = await generateRecoveryReply({
          harnesses,
          userMessage: msg.text,
          personaName: input.persona,
          signal: controller.signal,
        });
      } finally {
        clearTimeout(recoveryFirstTick);
        clearInterval(recoveryTypingTimer);
        sendTypingStop();
      }
      if (!recoveryText?.trim() || (wokenByPhantom && isSilenceToken(recoveryText))) {
        recoveryText = "⚠️ That turn failed before I could finish — please ask me again.";
      }
    }

    // A recovery reply REPLACES whatever streamed: the streamed text is a
    // half-finished answer (usually just the narration line), so sending only
    // its suffix would deliver nothing.
    const fullReply = recoveryText ?? finalReply ?? streamedReply;
    let outText: string;
    if (recoveryText) {
      outText = recoveryText;
    } else if (fullReply.trim().length === 0) {
      outText = "";
    } else {
      outText = resolveOutgoingSuffix(
        fullReply,
        streamedReply,
        consumedReplyChars,
      );
    }
    // Persist a model-requested reply-mode change (via meta.replyMode) for
    // future turns, mirroring core/engine.ts.
    if (requestedReplyMode === "default") {
      await clearReplyModeOverride({
        persona: input.persona,
        conversation: conversationKey,
      });
    } else if (requestedReplyMode) {
      await setReplyModeOverride({
        persona: input.persona,
        conversation: conversationKey,
        mode: requestedReplyMode,
      });
    }
    // Re-read the override after the harness finishes so a mid-turn
    // `phantombot reply-mode voice|text` call affects THIS reply too. Never
    // switch INTO voice once text bubbles have already streamed — that would
    // mix wire formats and duplicate content for one answer.
    //
    // "Already streamed" means bubbles that were PUBLISHED, counted where
    // they are sent — the same test core/engine.ts applies. It must not be
    // `consumedReplyChars > 0`: that also counts pre-tool text a voice-out
    // turn consumed without sending, which silently downgraded a spoken
    // reply to text whenever the model said a line before running a tool.
    modalityOverride = await getReplyModeOverride({
      persona: input.persona,
      conversation: conversationKey,
      ttlMs: DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
    });
    willReplyWithVoice = resolveWillReplyWithVoice(modalityOverride);
    if (
      willReplyWithVoice &&
      (narrationBubblesSent > 0 || finalBubblesSent > 0)
    ) {
      willReplyWithVoice = false;
    }

    // Voice-out: speak only the answer — the text after the last tool, not the
    // pre-tool narration the model wrote anyway (resolveSpokenReply) — as ONE
    // voice note (voiceNoteSegments splits only past the TTS request limit).
    // In a group, a handoff (the reply from the first paragraph that
    // @mentions someone other than the person being answered) goes out as
    // TEXT after it: a mention inside audio wakes nobody. On any synth
    // failure, fall back to text. Text streaming is disabled in voice mode, so
    // nothing was sent before this.
    if (willReplyWithVoice && fullReply.trim().length > 0) {
      // A card is never spoken: say the summary the phantom wrote above it.
      const answer = stripOpenUiCards(
        recoveryText ??
        resolveSpokenReply(fullReply, streamedReply, toolBoundaries),
      );
      const { spoken, handoff } =
        msg.groupId && !recoveryText
          ? splitSpokenHandoff(answer, voiceHandoffNames())
          : { spoken: answer, handoff: "" };
      for (const segment of voiceNoteSegments(spoken)) {
        const r = await synthesize(input.config, segment);
        if (r.ok) {
          try {
            if (msg.groupId) {
              await transport.sendGroupVoice(
                msg.groupId,
                recipientsFor(msg),
                r.audio.data,
                r.audio.mime,
              );
            } else {
              await transport.sendVoice(senderHex, r.audio.data, r.audio.mime);
            }
          } catch (e) {
            log.warn("phantomchat: sendVoice failed; falling back to text", {
              error: (e as Error).message,
            });
            await sendBubble(spoken);
            break;
          }
        } else {
          log.warn("phantomchat: TTS failed; falling back to text", {
            error: r.error,
          });
          await sendBubble(spoken);
          break;
        }
      }
      await sendTextReply(handoff);
      return;
    }

    await sendTextReply(outText);
  };

  // A DM whose text begins with "/" is a candidate control command. Media
  // messages never take the slash path. In a GROUP only the thread-scoped
  // commands in GROUP_SLASH_COMMANDS do (#801); any other group "/…" line
  // (a path, a process-level command) stays an ordinary turn, so it can still
  // carry an attachment's caption.
  const isControlCommand = (msg: ChannelMessage): boolean => {
    if (msg.media) return false;
    const text = msg.text.trim();
    if (!text.startsWith("/")) return false;
    if (!msg.groupId) return true;
    return GROUP_SLASH_COMMANDS.has(slashCommandName(text));
  };

  // Is this group slash command addressed to THIS bot? Same rules as Telegram
  // (core/engine.ts), with persona names standing in for @usernames:
  //   - alone in the group with humans → always ours;
  //   - `/cmd@name` → ours only if `name` is us;
  //   - `/cmd` that names bots in its text (`/reset robbie`) → ours only if
  //     one of them is us;
  //   - bare `/cmd` → ours only if the thread is currently with us (sticky).
  // Read-only: no profile-cache misses beyond the fetch handle() does anyway,
  // no lastAddressed or buffer mutation.
  const groupSlashIsForUs = async (msg: ChannelMessage): Promise<boolean> => {
    const memberHexes = msg.groupMemberHexes ?? [];
    await ensureProfiles([msg.senderId, ...memberHexes]);
    const roster = buildRoster(memberHexes);
    const otherBotPresent =
      roster.length > 1 ||
      memberHexes.some((h) => h.toLowerCase() !== ourHex && isBot(h));
    if (!otherBotPresent) return true;
    const self = selfName.toLowerCase();
    const target = slashCommandTarget(msg.text);
    if (target) return target.toLowerCase() === self;
    const named = matchPersonaNames(msg.text, roster);
    if (named.length > 0) return named.some((n) => n.toLowerCase() === self);
    return (groupChats.get(msg.conversationId)?.lastAddressed ?? []).some(
      (n) => n.toLowerCase() === self,
    );
  };

  // Slash commands (/stop, /reset, /status, /harness, /coder, /help, …) are
  // handled INLINE — bypassing the per-conversation turn chain — so /stop can abort a
  // turn that is currently hung in that chain (a queued /stop would never run
  // until the very turn it is meant to kill had finished). In a group only the
  // principal's /reset and /stop, addressed to this bot, are handled here
  // (#801); everything else in a group falls through to a normal turn, exactly
  // as before.
  // Unknown commands (handleSlashCommand → null) also fall through to a normal
  // turn, since some personas treat e.g. /remember as plain input. That
  // fall-through keeps the dispatch options the coalescer gave the message
  // (#742): a follower that only looks like a command must stay a follower,
  // or its interrupt flushes an attachment enqueued a moment earlier.
  const runSlash = async (
    msg: ChannelMessage,
    alsoReceipt?: string[],
    opts?: MediaCaptionDispatchOptions,
  ): Promise<void> => {
    const tier = authorize(msg);
    if (tier === "drop") return;
    const senderHex = msg.senderId;
    if (
      msg.groupId &&
      (tier !== "trusted" || isBot(senderHex) || !(await groupSlashIsForUs(msg)))
    ) {
      // Not the principal's command for us: the pre-#801 group behaviour, an
      // ordinary turn that handle() gates (and stays quiet on) as usual.
      enqueue(msg, alsoReceipt, opts);
      return;
    }
    const result = await handleSlashCommand(msg.text, {
      chatId: msg.conversationId,
      persona: input.persona,
      // Slash commands are PRIVILEGED — /restart, /update, /reset destroy
      // state or control the process. Only a principal may take that path. A
      // relay's "/…" line is not a command from the bridge, it is text
      // somebody typed on another network: the shared dispatcher returns null
      // for it and the `result === null` branch below runs it as an ordinary
      // screened turn.
      principalAuthenticated: tier === "trusted",
      // Must match handle()'s conversationKey EXACTLY so /reset and /coder
      // target the same persisted history: the group thread for a group, else
      // the sender's DM. senderId is already lowercase hex (the channel
      // lowercases rumor.pubkey).
      conversation: msg.groupId
        ? `phantomchat:group:${msg.groupId}`
        : `phantomchat:${senderHex}`,
      memory: input.memory,
      // Same array runTurn uses, so /harness reordering sticks for next turn.
      harnesses,
      startedAt: serverStartedAt,
      activeTurn: activeTurns.get(msg.conversationId),
      config: input.config,
      runningPersonas: input.runningPersonas,
      lifecycleAccounts: input.lifecycleAccounts,
      serviceControl: input.serviceControl,
      embedded: input.embedded,
      // /stop flushes the same per-conversation backlog an interrupt does.
      flushBacklog: () => backlog.flush(msg.conversationId, "stop"),
      // Our own PhantomChat address, for the /status `phantomchat:` line.
      phantomchatNpub: ourNpub,
      // No @username on Nostr: in a group the persona name plays that role,
      // so a `/reset@kai` that slipped through is still refused here.
      ...(msg.groupId ? { botUsername: selfName } : {}),
    }).catch((e: unknown) => {
      log.warn("phantomchat: slash command failed", {
        error: (e as Error).message,
        sender: senderHex.slice(0, 12) + "…",
      });
      return undefined; // error: drop (don't run a failed command as a turn)
    });

    if (result === undefined) return; // errored — already logged
    if (result === null) {
      // Not a command we own — run it as a normal turn instead, with the same
      // receipts and follower rights it arrived with (#742).
      enqueue(msg, alsoReceipt, opts);
      return;
    }
    try {
      if (msg.groupId) {
        // Answer in the group, to the same member set the reply path uses.
        await transport.sendGroupMessage(msg.groupId, recipientsFor(msg), result.reply);
      } else {
        await transport.sendMessage(senderHex, result.reply);
      }
      // /update and /restart fire their side effect AFTER the reply lands, so
      // the user sees "restarting…" before the process is SIGTERM'd.
      if (result.afterSend) await result.afterSend();
    } catch (e) {
      log.warn("phantomchat: slash reply send failed", {
        error: (e as Error).message,
        sender: senderHex.slice(0, 12) + "…",
      });
    }
  };

  // Serialize per conversation: chain the new work onto that conversation's
  // last promise. Keyed on conversationId so a group turn and a DM turn from
  // the same person run in parallel (which is the point of per-conversation
  // chains); senderId would serialize them behind each other.
  type QueuedMessage = { msg: ChannelMessage; alsoReceipt?: string[]; epoch: number; consumed: boolean };
  const pendingMessages = new Map<string, QueuedMessage[]>();
  const fromTeamPhantom = (msg: ChannelMessage): boolean =>
    !!msg.groupId && isTeamMember(msg) && authorize(msg) === "trusted" &&
    isBot(msg.senderId) && msg.senderId.toLowerCase() !== ourHex;
  const mentionsUs = (msg: ChannelMessage): boolean =>
    matchAtMentions(msg.text ?? "", [selfName]).length > 0;
  const batchable = (msg: ChannelMessage): boolean =>
    fromTeamPhantom(msg) && !msg.media && mentionsUs(msg) &&
    isHandoff(msg.text ?? "", msg.senderId, msg.groupMemberHexes ?? []);
  // A teammate phantom talking past us (narration, a split reply's earlier
  // bubbles, a handoff to someone else). It can never wake us, so it must not
  // split a batch: it rides along in order instead.
  const isChatter = (msg: ChannelMessage): boolean =>
    fromTeamPhantom(msg) && !mentionsUs(msg);
  const enqueue = (
    msg: ChannelMessage,
    alsoReceipt?: string[],
    opts?: MediaCaptionDispatchOptions,
  ): void => {
    const key = msg.conversationId;

    // INTERRUPT (#301): a new ordinary message arriving while a turn is running
    // means "stop what you're doing and listen to me." Abort the active turn
    // AND discard everything queued behind it — otherwise the bot grinds
    // through instructions the user has already superseded. Silent by design:
    // only `/stop` tells the user what it threw away. Gated on an active turn
    // so that a burst of messages sent while idle is still answered in full.
    //
    // ONE ARRIVAL, ONE INTERRUPT: the coalescer splits a single user action into
    // several messages (a held attachment plus its text, then the burst's extra
    // files). Only the first of them may interrupt, hence `opts.interrupt` — an
    // interrupt FLUSHES the queue, so a follower interrupting would throw away
    // the very message the burst just delivered.
    //
    // GROUP SCOPING: in a multi-bot group every bot's instance sees every
    // message over the shared relay, so an unscoped interrupt lets a message
    // addressed to a SIBLING abort THIS bot's in-flight work. The interrupt
    // must therefore pass the same two gates handle() applies before it runs a
    // turn: (1) bot senders are always ignored (cascade kill), and (2) when
    // another bot shares the group, the message must EXPLICITLY name this bot.
    //
    // Why explicit-name-only instead of the full decideGroupReply gate: the
    // follow-up arm of decideGroupReply reads lastAddressed, which is only
    // written in handle(). While a turn is active, later messages from the
    // same peer are queued BEHIND that turn, so handle() hasn't run for them
    // and lastAddressed is stale — a handoff ("kai, you take Y") followed by
    // a bare follow-up ("and also Z") would read lastAddressed=["lena"] and
    // abort Lena's in-flight turn, AND the backlog flush would silently drop
    // the queued handoff. Net: work killed, replacement lost. Requiring an
    // explicit name match keeps the enqueue check stateless: an unaddressed
    // follow-up just queues behind the running turn (mild UX cost — "stop,
    // do Y instead" must name the bot — but strictly safe), while handle()
    // still applies the full lastAddressed logic when the message runs.
    // Both checks here are READ-ONLY — no profile fetch, no
    // lastAddressed/buffer mutation; handle() re-decides authoritatively when
    // the message actually runs. A cold profile cache degrades to the old
    // behaviour (interrupt fires), never to a lost interrupt.
    let interrupt = opts?.interrupt !== false && !isBot(msg.senderId);
    if (interrupt && msg.groupId) {
      const memberHexes = msg.groupMemberHexes ?? [];
      if (otherBotIn(memberHexes)) {
        const roster = buildRoster(memberHexes);
        interrupt = matchPersonaNames(msg.text ?? "", roster).some(
          (n) => n.toLowerCase() === selfName.toLowerCase(),
        );
      }
    }
    const active = interrupt ? activeTurns.get(msg.conversationId) : undefined;
    if (active) {
      const dropped = backlog.flush(msg.conversationId, "interrupt");
      log.info("phantomchat: new message — interrupting active turn", {
        sender: msg.senderId.slice(0, 12) + "…",
        elapsedS: ((Date.now() - active.startTime) / 1000).toFixed(1),
        droppedQueued: dropped,
      });
      active.controller.abort("interrupt");
    }

    // Captured synchronously, before the callback is attached — see the
    // Telegram engine for the full rationale.
    const epoch = backlog.enqueue(msg.conversationId);
    const entry: QueuedMessage = { msg, alsoReceipt, epoch, consumed: false };
    const pending = pendingMessages.get(key) ?? [];
    pending.push(entry);
    pendingMessages.set(key, pending);
    const prev = chains.get(key) ?? Promise.resolve();
    const next = prev
      .catch(() => {
        // A failed prior turn must not poison the chain — swallow so the next
        // message for this peer still runs.
      })
      .then(async () => {
        // Superseded while queued — evaporate without running.
        const queued = pendingMessages.get(key)!;
        if (entry.consumed) return;
        queued.splice(queued.indexOf(entry), 1);
        if (!backlog.claim(key, epoch)) return;
        const waitingAtFront = new Set(queued);
        if (batchable(msg)) {
          // Refresh before consuming followers: a stale bot flag can resolve
          // to a human, who must keep their own turn and remain a barrier.
          const refresh = [msg];
          for (const extra of queued) {
            if (!batchable(extra.msg) && !isChatter(extra.msg)) break;
            refresh.push(extra.msg);
          }
          await ensureProfiles(refresh.flatMap(m => [m.senderId, ...(m.groupMemberHexes ?? [])]));
        }
        if (!batchable(msg)) {
          await handle(msg, alsoReceipt);
          return;
        }
        const candidates = [entry];
        // Snapshot only the phantom messages already waiting, up to the last
        // handoff among them: teammate chatter BETWEEN handoffs comes along in
        // order, chatter after the last one stays queued for the next turn's
        // context (it may be the first half of a handoff still arriving). A
        // human message, or media that mentions us, is a barrier; later
        // arrivals belong to a later turn.
        let take = 0;
        for (let i = 0; i < queued.length; i++) {
          const next = queued[i]!;
          if (!waitingAtFront.has(next)) break;
          if (batchable(next.msg)) take = i + 1;
          else if (!isChatter(next.msg)) break;
        }
        while (take-- > 0) {
          const extra = queued.shift()!;
          extra.consumed = true;
          if (backlog.claim(key, extra.epoch)) candidates.push(extra);
        }
        const admitted: BatchItem[] = [];
        const paused: ChannelMessage[] = [];
        for (const candidate of candidates) {
          const chatter = !mentionsUs(candidate.msg);
          // Also counts a handoff between two OTHER phantoms, in queue order.
          const wakes = await admitPhantomWake(candidate.msg);
          if (wakes || (chatter && admitted.length && !paused.length)) {
            admitted.push({ msg: candidate.msg, chatter: !wakes });
          } else paused.push(candidate.msg);
        }
        // Same bound the catch-up preamble has; handoffs are never dropped.
        let excess = admitted.filter((i) => i.chatter).length - GROUP_BUFFER_MAX;
        const batch = admitted.filter((i) => !i.chatter || excess-- <= 0);
        if (batch.length) await handle(batch[0]!.msg, undefined, batch.slice(1));
        // Over-budget messages remain later context, never instructions folded
        // into the last permitted turn just because they shared its batch.
        for (const message of paused) await observeGroupMessage(message);
      });
    chains.set(key, next);
    inFlight.add(next);
    void next.finally(() => {
      inFlight.delete(next);
      // Drop the chain entry once it's the tail and settled, so the map doesn't
      // grow without bound across many conversations.
      if (chains.get(key) === next) {
        chains.delete(key);
        pendingMessages.delete(key);
        // Settled tail for this peer: release its backlog slot as well so
        // `slots` doesn't accumulate one entry per conversation forever. `release`
        // no-ops while anything is still pending, so a live epoch is safe.
        backlog.release(msg.conversationId);
      }
    });
  };

  if (!channel.listen) {
    throw new Error("phantomchat channel does not implement listen()");
  }

  // Finish any delete cleanup (index rewrite, inbox file) an earlier run could
  // not: tracked in inFlight, never blocks startup, never throws.
  {
    const p = drainRedactionCleanup({ memory: input.memory, persona: input.persona })
      .then(() => {})
      .catch(() => {});
    inFlight.add(p);
    void p.finally(() => inFlight.delete(p));
  }

  // ===================== VAULT SECRET =====================
  // A `vault-secret` envelope or a typed `/secret NAME value` (channel.ts step
  // 7a). Never a turn: the value goes to the persona vault and nowhere else,
  // the reply names the secret only, and a one-line note turn (no value) tells
  // later turns that it arrived. Only the trusted principal, in a direct chat,
  // may write. Every reply goes to the sender's DM, never into a group.
  const storeSecret = input.storeVaultSecret ?? storeVaultSecret;
  const runVaultSecret = async (msg: ChannelMessage): Promise<void> => {
    const request = msg.vaultSecret!;
    const tier = authorize(msg);
    if (tier === "drop") return;
    const senderHex = msg.senderId;
    // A phantom never writes a vault and never gets a reply: a phantom's line
    // that starts with /secret (a quoted usage line) must not start a
    // bot-to-bot exchange. Dropped silently, value and all. The sender's
    // kind-0 is resolved first (cached), as the turn path does.
    await ensureProfiles([senderHex]);
    if (isBot(senderHex)) {
      log.info("phantomchat: vault secret", {
        persona: input.persona,
        sender: senderHex.slice(0, 12) + "…",
        result: "dropped-bot",
      });
      return;
    }
    const reply = (text: string): Promise<void> =>
      transport.sendMessage(senderHex, text).catch((e: unknown) => {
        log.warn("phantomchat: vault secret reply failed", {
          error: (e as Error).message,
        });
      });
    if (!msg.groupId && msg.messageId) {
      // Stop the app's retry layer re-sending the secret.
      void transport.sendDeliveryReceipt(senderHex, msg.messageId).catch(() => {});
    }
    const outcome = (result: string): void =>
      log.info("phantomchat: vault secret", {
        persona: input.persona,
        sender: senderHex.slice(0, 12) + "…",
        name: request.name.slice(0, 128),
        result,
      });
    if (request.problem === "group" || msg.groupId) {
      outcome("refused-group");
      await reply(SECRET_GROUP_REFUSAL);
      return;
    }
    if (tier !== "trusted") {
      outcome("refused-not-owner");
      await reply(SECRET_NOT_OWNER);
      return;
    }
    if (request.problem === "usage" || request.value === undefined) {
      outcome("usage");
      await reply(SECRET_USAGE);
      return;
    }
    const refusal = secretNameRefusal(request.name);
    if (refusal) {
      outcome("refused-name");
      await reply(`Not saved. ${refusal}`);
      return;
    }
    const valueRefusal = secretValueRefusal(request.value);
    if (valueRefusal) {
      outcome("refused-value");
      await reply(`Not saved. ${valueRefusal}`);
      return;
    }
    const stored = await storeSecret(
      personaDir(input.config, input.persona),
      request.name,
      request.value,
    );
    if (!stored.ok) {
      outcome("failed");
      log.warn("phantomchat: vault secret write failed", {
        persona: input.persona,
        name: request.name,
        error: stored.error,
      });
      await reply(`Not saved. The vault write for ${request.name} failed. Check the phantombot log.`);
      return;
    }
    outcome(stored.replaced ? "replaced" : "saved");
    const note = secretNoteTurns(request.name, stored.replaced === true);
    await input.memory
      .appendTurnPair(
        {
          persona: input.persona,
          conversation: `phantomchat:${senderHex.toLowerCase()}`,
          role: "user",
          text: note.user,
          source: "principal",
          origin: "channel",
        },
        {
          persona: input.persona,
          conversation: `phantomchat:${senderHex.toLowerCase()}`,
          role: "assistant",
          text: note.assistant,
          origin: "channel",
        },
      )
      .catch((e: unknown) =>
        log.debug("phantomchat: vault secret note failed", {
          error: (e as Error).message,
        }),
      );
    await reply(note.assistant);
  };

  // Route ONE inbound message to its handler: a reaction turn, an inline slash
  // command, or a normal turn on the per-conversation chain. Extracted from the
  // listen() loop so the media→caption coalescer below can dispatch a message it
  // has been holding (see mediaCaptionCoalescer.ts).
  const route = (
    msg: ChannelMessage,
    alsoReceipt?: string[],
    opts?: MediaCaptionDispatchOptions,
  ): void => {
    if (msg.deletion) {
      // DELETE FOR EVERYONE. Runs off the per-conversation chain (no turn, no
      // reply) but is tracked in inFlight so shutdown waits for it. Any sender
      // the gate admits may delete; the ledger matches only their OWN messages.
      // The notification arrives as a 1:1 message (no groupId), so a team
      // member who is not allow-listed would fail the gate even though their
      // team-group message was stored: admit any current team-roster member.
      if (authorize(msg) === "drop" && !inAnyTeamRoster(msg.senderId)) return;
      noteDeleted(msg.senderId, msg.deletion.messageIds);
      dropDeletedFromBuffers(msg.senderId, msg.deletion.messageIds);
      const p = purgeDeletedMessages({
        memory: input.memory,
        persona: input.persona,
        sender: msg.senderId,
        messageIds: msg.deletion.messageIds,
      }).then(() => {});
      inFlight.add(p);
      void p.finally(() => inFlight.delete(p));
      return;
    }
    if (msg.vaultSecret) {
      // Off the per-conversation chain (no turn), tracked so shutdown waits.
      const p = runVaultSecret(msg).catch((e: unknown) =>
        log.warn("phantomchat: vault secret failed", {
          error: (e as Error).message,
        }),
      );
      inFlight.add(p);
      void p.finally(() => inFlight.delete(p));
      return;
    }
    if (msg.reaction) {
      // EMOJI REACTION (wake-but-silent). Runs off the per-conversation chain — a
      // reaction is rare, low-stakes context, so it neither interrupts nor
      // queues behind live turns — but is tracked in inFlight so shutdown /
      // oneShot drains it. Gated by the SAME auth gate as messages: the
      // reaction turn writes memory (the capture), so only an allow-listed
      // principal may run it. A non-allowed reactor is dropped silently.
      // Trusted-only: a reaction turn writes memory (the capture) and takes no
      // screened input, so a relay bridge never gets one either.
      if (authorize(msg) !== "trusted") return;
      const reaction = msg.reaction;
      const conversationKey = `phantomchat:${reaction.conversationId}`;
      const targetText = recentOutbound.lookup(
        reaction.conversationId,
        reaction.targetMessageId,
      );
      const p = runReactionTurn({
        reaction,
        targetText,
        persona: input.persona,
        conversation: conversationKey,
        agentDir: input.agentDir,
        harnesses,
        memory: input.memory,
        idleTimeoutMs: input.config.harnessIdleTimeoutMs,
        hardTimeoutMs: input.config.harnessHardTimeoutMs,
        softTimeoutMs: input.config.harnessSoftTimeoutMs,
        nudgeCap: input.config.harnessNudgeCap,
        toolTimeoutMs: input.config.harnessToolTimeoutMs,
        thinkingTimeoutMs: input.config.harnessThinkingTimeoutMs,
        startupTimeoutMs: input.config.harnessStartupTimeoutMs,
        promptCache: input.config.promptCache,
        trusted: true,
        send: (text) => transport.sendMessage(reaction.conversationId, text),
        retrieve: makeRetriever(
          input.config,
          input.persona,
          input.agentDir,
          conversationKey,
        ),
        pullFacts: makeDurableFactPuller(
          input.config,
          input.persona,
          conversationKey,
          input.memory,
        ),
        signal: input.signal,
      }).then(
        () => {},
        (e: unknown) =>
          log.warn("phantomchat: reaction turn threw", {
            error: (e as Error).message,
          }),
      );
      inFlight.add(p);
      void p.finally(() => inFlight.delete(p));
    } else if (isControlCommand(msg)) {
      // Handle inline (off the per-conversation chain) but still track it in inFlight
      // so oneShot tests and clean shutdown wait for it to settle.
      const p = runSlash(msg, alsoReceipt, opts);
      inFlight.add(p);
      void p.finally(() => inFlight.delete(p));
    } else {
      enqueue(msg, alsoReceipt, opts);
    }
  };

  // ===================== MEDIA → CAPTION COALESCER =====================
  // A client that publishes an attachment and its typed text as TWO events
  // delivers a media-only message followed by the sentence that explains it,
  // and the server runs a turn per message — so the phantom answers the
  // attachment with no idea what was asked, then reads the question. Hold a
  // bare attachment for a short window and merge the text into it when that
  // text lands, so the attachment arrives carrying its caption — the wire shape
  // every client already understands. On expiry the attachment is dispatched
  // alone, exactly as before. See mediaCaptionCoalescer.ts for the contract.
  const coalescer = new MediaCaptionCoalescer({
    dispatch: (msg, alsoReceipt, opts) => route(msg, alsoReceipt, opts),
    // A slash command is handled by runSlash, which never runs a turn, so it
    // cannot carry a caption: a control command must not absorb an attachment.
    // The media and non-empty-text clauses repeat the class default rather than
    // relying on it: this override REPLACES that predicate, and `isControlCommand`
    // is false for every media message, so leaving them out would make each
    // incoming attachment a caption candidate. The coalescer also guards the
    // media case itself (belt and braces — the failure mode is silent data loss).
    canCarryCaption: (m) =>
      m.media === undefined && m.text.trim().length > 0 && !isControlCommand(m),
  });

  // Drive the inbound stream. In production listen() runs until the signal
  // aborts. Under oneShot, tests feed a fixed set of gift-wraps and then abort
  // the signal; listen()'s loop drains its queue and completes, so this
  // for-await ends naturally and we fall through to draining inFlight.
  // Hold notices into the owner's open groups (#768): a count only, sent out
  // of band (never a turn), and a group we can no longer reach just misses it.
  const stopHoldRelay = startHoldRelay(holdRelay, async (thread, notices) => {
    const g = holdGroups.get(thread);
    if (!g) return;
    await transport.sendGroupMessage(g.groupId, g.members, groupHoldLine(holdCount(notices)));
  }, input.holdRelayPollMs);
  try {
    for await (const msg of channel.listen(input.signal)) {
      // A group control message carries a name and/or a membership change and
      // nothing else: no catch-up entry, no turn.
      if (msg.groupName || msg.groupMembership) {
        if (msg.groupName) await noteGroupName(msg).catch(() => {});
        if (msg.groupMembership) await noteTeamMembership(msg).catch(() => {});
        continue;
      }
      // A delete or a vault secret carries no text and no capability tags:
      // route it straight away, before the card gate reads its (absent) tags
      // as "cannot draw" and before any buffer or coalescer can hold it.
      if (msg.deletion || msg.vaultSecret) {
        route(msg);
        continue;
      }
      // Before anything else, so the auth gate sees the principal's latest
      // member list for this group (history included: it rebuilds the team
      // after a restart).
      await noteTeamRoster(msg).catch(() => {});
      // The card gate reads each person's LATEST message (history included),
      // ordered by the message's OWN instant — groupMembersAt in a group,
      // sentAt in a DM — so a message delivered late cannot overrule a newer
      // one. Arrival time is only the last resort for a message with neither.
      cardCaps.record(
        msg.conversationId,
        msg.senderId,
        msg.openuiCapable === true,
        msg.groupMembersAt ?? msg.sentAt ?? Date.now(),
      );
      activityCaps.record(
        msg.conversationId,
        msg.senderId,
        msg.activityCapable === true,
        msg.groupMembersAt ?? msg.sentAt ?? Date.now(),
      );
      // History is context only: filed in arrival order, before any live
      // message behind it, and kept away from the coalescer, media download
      // and the turn path entirely.
      if (msg.history) {
        await recordGroupHistory(msg).catch((e: unknown) =>
          log.debug("phantomchat: group history entry failed", {
            error: (e as Error).message,
          }),
        );
        continue;
      }
      coalescer.accept(msg);
    }
  } finally {
    // Awaited: a hold notice already being sent finishes before we drain and
    // hand the transport back, instead of publishing into a torn-down pool.
    await stopHoldRelay();
  }

  // Whatever is still waiting for a caption goes out as-is: a hold must never
  // swallow a message at shutdown or at the end of a oneShot drain. If the
  // signal is already aborted the process is tearing down, so dispatching would
  // only start a turn that cannot finish (and would download nothing) — drain
  // the hold instead of failing loudly.
  if (input.signal?.aborted !== true) coalescer.flushAll();
  else coalescer.discardAll();

  // Drain in-flight turns so callers (and tests) can assert on what was sent
  // without racing the workers.
  await Promise.allSettled([...inFlight]);
}
