/**
 * Channel conversational engine.
 *
 * The streaming turn engine (`processChatMessage`) and the long-poll server
 * loop (`runTelegramServer`) — the heart of the chat channel. Moved here
 * VERBATIM from the former monolithic channels/telegram.ts (#162): same
 * logic, same order, same control flow. The only edits in the move were
 * import-path updates and the channel-agnostic retyping already established
 * in core/types.ts.
 *
 * This is the layer the channel abstraction is designed around: today it
 * drives a Telegram `TelegramTransport` directly via `transport.getUpdates`.
 * The future seam for new channels (Matrix, …) is `Channel.listen()` /
 * `Channel.encrypt|decrypt` in core/types.ts — adopting them here is a
 * later, separate step (see the seam docs in core/types.ts); doing so today
 * would risk a behaviour change in the offset-advance / long-poll logic.
 */

import { stripOpenUiCards } from "../openui.ts";
import { mkdir, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, join } from "node:path";

import {
  DEFAULT_CHATTINESS,
  DEFAULT_TELEGRAM_STREAMING,
  type Config,
} from "../../config.ts";
import type { Harness } from "../../harnesses/types.ts";
import {
  sttSupport,
  synthesize,
  transcribe,
  ttsSupported,
} from "../../lib/audio.ts";
import {
  clearReplyModeOverride,
  DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
  getReplyModeOverride,
  normalizeReplyModeRequest,
  setReplyModeOverride,
  touchReplyModeOverride,
  type ReplyMode,
  type ReplyModeRequest,
} from "../../lib/replyMode.ts";
import { DEFAULT_STT_TIMEOUT_MS } from "../../lib/voice.ts";
import type { WriteSink } from "../../lib/io.ts";
import { log } from "../../lib/logger.ts";
import { resolveNarrationEnabled } from "../../lib/chattiness.ts";
import type { ServiceControl } from "../../lib/systemd.ts";
import type { MemoryStore } from "../../memory/store.ts";
import { runTurn } from "../../orchestrator/turn.ts";
import { generateRecoveryReply } from "../../orchestrator/recovery.ts";
import { makeRetriever } from "../../orchestrator/retrieval.ts";
import { makeTurnIndexer } from "../../orchestrator/turnIndexer.ts";
import {
  makeDurableFactPuller,
  makeFactExtractor,
} from "../../orchestrator/durableFacts.ts";
import { makeScreener } from "../../orchestrator/screen.ts";
import {
  type ActiveTurnHandle,
  handleSlashCommand,
  slashCommandTarget,
  TELEGRAM_BOT_COMMANDS,
} from "../commands.ts";
import type { LifecycleAccount } from "../../lib/lifecycleBroadcast.ts";
import { ConversationBacklog } from "./backlog.ts";
import { loadPhantomchatPersonaConfig } from "../phantomchat/personaStore.ts";
import { RecentOutbound, runReactionTurn } from "./reactions.ts";
import {
  hasTextSubstance,
  splitIntoSegments,
  StreamSegmenter,
} from "../streamSegmenter.ts";
import {
  createNarrationController,
  resolveOutgoingSuffix,
  resolveSpokenReply,
  voiceNoteSegments,
  segmenterOptionsFor,
} from "./streaming.ts";
import {
  formatAttachmentUserText,
  formatReplyToContext,
  inboxDir,
  stripBotMention,
  TELEGRAM_BOT_DOWNLOAD_CAP_BYTES,
} from "../telegram/parse.ts";
import type { TelegramMessage } from "../telegram/parse.ts";
import type { TelegramTransport } from "../telegram/transport.ts";
import {
  decideGroupReply,
  formatGroupContext,
  GROUP_BUFFER_MAX,
  matchPersonaNames,
} from "./routing.ts";
import type { GroupChatState } from "./routing.ts";
import { abortReasonString, persistInterruptedTurn } from "./interrupted.ts";
import {
  HoldThreadRelay,
  groupHoldLine,
  holdCount,
  startHoldRelay,
} from "../../lib/holdRelay.ts";
import {
  captureNudgeForTurn,
  CHAT_REPLY_INSTRUCTION,
  VOICE_REPLY_INSTRUCTION,
  voiceUnavailableMessage,
} from "./prompts.ts";

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Delay (ms) before the opening typing/recording indicator is re-emitted once.
 * Small enough to feel instant, long enough for a just-(re)connecting relay
 * socket to come up so the second tick lands. See `emitOpeningIndicator`.
 */
export const OPENING_INDICATOR_REEMIT_MS = 600;

/**
 * Robust opening indicator — the fix for the flaky typing/recording dots.
 *
 * The first indicator tick of a turn races transport connection state. On
 * Telegram that's a cheap idempotent HTTP `sendChatAction`, but on PhantomChat
 * the indicator is a fire-and-forget EPHEMERAL Nostr event (kind-20001): relays
 * do not store it, so if the relay socket isn't OPEN at the instant we publish,
 * the tick is silently dropped. On a FAST turn — the reply lands before the 2s
 * throttle would fire a second refresh — that single dropped tick means the
 * user sees NO indicator at all. That's the intermittent "typing dots don't
 * show" Andrew keeps hitting.
 *
 * Fix: emit the opening tick immediately AND schedule exactly ONE more a short
 * moment later (`OPENING_INDICATOR_REEMIT_MS`), by which point the pool has had
 * time to (re)connect — so a single cold-socket drop can no longer swallow the
 * whole indicator. Returns a cancel handle the turn invokes on completion so
 * the delayed pulse never fires into an already-finished turn. Idempotent and
 * harmless on Telegram (a second chat-action is free).
 *
 * The timer fns are injectable so the regression test drives the schedule
 * deterministically instead of waiting on a wall-clock delay.
 */
export function emitOpeningIndicator(
  sendStatus: () => void,
  opts?: {
    extraPulseDelayMs?: number;
    // Handle typed as `unknown` so the seam is agnostic to the runtime's timer
    // handle shape (bun's `Timer` vs Node's `Timeout`); the real globals and a
    // test's counter-based stub both satisfy it.
    setTimeoutFn?: (fn: () => void, ms: number) => unknown;
    clearTimeoutFn?: (handle: unknown) => void;
  },
): () => void {
  const delay = opts?.extraPulseDelayMs ?? OPENING_INDICATOR_REEMIT_MS;
  const setT: (fn: () => void, ms: number) => unknown =
    opts?.setTimeoutFn ?? setTimeout;
  const clearT: (handle: unknown) => void =
    opts?.clearTimeoutFn ?? (clearTimeout as (handle: unknown) => void);

  // Pulse 1 — immediate, so the dots appear the instant the turn starts.
  sendStatus();

  // Pulse 2 — once, after the relay has had a beat to connect.
  const handle = setT(() => sendStatus(), delay);

  let cancelled = false;
  return () => {
    if (cancelled) return;
    cancelled = true;
    clearT(handle);
  };
}

/**
 * Background indicator keepalive — keeps the typing/recording dots visible
 * across the silent gaps where a harness legitimately emits NO chunks for a
 * while and Telegram's chat-action would otherwise expire after ~5s, making
 * the bot look frozen. Two such gaps:
 *
 *   1. Turn start → first chunk. A model that reasons WITHOUT streaming its
 *      thinking deltas (pi routed to an OpenRouter-served model, or a failover
 *      from a rate-limited claude down to pi) produces nothing at all until
 *      its first token — a multi-minute silent think that reads as "hung".
 *   2. During tool execution — a harness may emit zero events while a tool runs
 *      (potentially minutes).
 *
 * A single reusable interval: `start()` arms it (idempotent — a second call
 * while running is a no-op), `stop()` disarms it. The caller arms it at turn
 * start and on each `progress`, and disarms it on the next
 * `text`/`heartbeat`/`done`/`error`/`finally` so a genuinely silent stream
 * (no gap in progress) still lets the indicator expire as the truthful
 * "frozen / no signal" cue.
 *
 * The timer fns are injectable so the regression test drives the schedule
 * deterministically instead of waiting on a wall-clock interval.
 */
export function createIndicatorKeepalive(
  tick: () => void,
  intervalMs: number,
  opts?: {
    // `unknown` handle: agnostic to the runtime's timer shape (bun `Timer` vs
    // Node `Timeout`); the real globals and a test's counter stub both satisfy it.
    setIntervalFn?: (fn: () => void, ms: number) => unknown;
    clearIntervalFn?: (handle: unknown) => void;
  },
): { start: () => void; stop: () => void; isRunning: () => boolean } {
  const setI: (fn: () => void, ms: number) => unknown =
    opts?.setIntervalFn ?? setInterval;
  const clearI: (handle: unknown) => void =
    opts?.clearIntervalFn ?? (clearInterval as (handle: unknown) => void);

  let handle: unknown;
  return {
    start() {
      if (handle !== undefined) return; // already running
      handle = setI(() => tick(), intervalMs);
    },
    stop() {
      if (handle === undefined) return;
      clearI(handle);
      handle = undefined;
    },
    isRunning() {
      return handle !== undefined;
    },
  };
}

export interface RunTelegramServerInput {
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
  transport: TelegramTransport;
  /**
   * Telegram account this listener is bound to. When omitted, falls
   * back to `config.channels.telegram` (single-bot legacy path).
   * `runRun()` always passes this explicitly so multi-persona listeners
   * each see their own token / allowlist / poll timeout.
   */
  account?: import("../../config.ts").TelegramAccount;
  /** Stop after one polling cycle. For tests. */
  oneShot?: boolean;
  /** Signal to stop the loop cleanly. */
  /** Hold-notice poll interval (#768). Tests only; default HOLD_RELAY_POLL_MS. */
  holdRelayPollMs?: number;
  signal?: AbortSignal;
  /**
   * Minimum gap between two `sendChatAction` calls (ms). Used to throttle
   * the per-chunk refresh so a fast stream-json burst doesn't fire
   * dozens of typing actions per second. Default 2000ms — well under
   * Telegram's ~5s chat-action lifetime, so the indicator stays solid
   * during continuous activity but vanishes within ~5s when the harness
   * goes silent (the truthful "frozen / no signal" cue). Tests pass a
   * smaller value for determinism.
   */
  typingThrottleMs?: number;
  out?: WriteSink;
  err?: WriteSink;
  /**
   * Optional override for the service control passed to /restart's
   * afterSend. Tests inject a stub so they can verify the channel
   * layer's "ack offset before fatal callback" ordering without
   * actually invoking systemctl on the developer's host. Production
   * leaves this undefined and /restart picks up the host backend.
   */
  serviceControl?: ServiceControl;
}

/**
 * The long-poll loop. Returns when signal is aborted, or after one
 * iteration if oneShot is set. Otherwise runs forever.
 *
 * Concurrency model:
 *
 *   - The polling loop never `await`s a turn directly. That was the
 *     bug that broke /stop in the old design — a hung tool call inside
 *     the harness blocked the polling loop, so even the next slash
 *     command from the same user couldn't be picked up off the wire.
 *
 *   - Slash commands are handled INLINE in the polling loop, so they
 *     respond immediately even when an LLM turn is running.
 *
 *   - Regular messages are queued onto a per-chat promise chain. Same
 *     chat → still serial (the LLM's history would get scrambled
 *     otherwise). Different chats → parallel.
 *
 *   - Each in-flight turn registers an AbortController under
 *     `activeTurns[chatId]` so /stop can abort it.
 *
 *   - On `oneShot`, we drain in-flight workers before returning so tests
 *     can assert on `transport.sent` without racing the workers.
 */
export async function runTelegramServer(
  input: RunTelegramServerInput,
): Promise<void> {
  const serverStartedAt = Date.now();
  // This persona's PhantomChat npub (its shareable address), if it has one, so
  // /status can show it on Telegram too. Resolved once at startup — the identity
  // is long-lived and per-persona. Side-effect-free: returns undefined when the
  // persona has no phantomchat.json / nsec, and never creates a key.
  const phantomchatNpub = loadPhantomchatPersonaConfig(input.agentDir)?.identity
    .npub;
  // Prefer the explicit per-listener account passed by runRun(); fall
  // back to the legacy single-bot field for older callers (tests, and
  // anyone embedding runTelegramServer directly).
  const tg = input.account ?? input.config.channels.telegram!;
  // The configured allowlist is numeric (Telegram user ids in config.toml).
  // The core carries the sender id as a channel-neutral string, so we compare
  // against the numeric set via `Number(senderId)` — an exact round-trip for
  // every real Telegram id (it was `String(id)` at ingest).
  const allowedSet = new Set(tg.allowedUserIds);
  const checkAllowed = (senderId: string): boolean =>
    allowedSet.size === 0 || allowedSet.has(Number(senderId));

  // /harness reorders this in place — keep a local mutable copy so we
  // don't mutate the caller's array.
  const harnesses: Harness[] = [...input.harnesses];

  // Active turns per chat — keyed by the string conversation id. Read by
  // /stop and /status.
  const activeTurns = new Map<string, ActiveTurnHandle>();

  // Per-chat promise chain so messages within one chat stay ordered.
  // We chain `next = prev.then(work)` and store `next` here. When the
  // next message arrives, it chains off the latest entry.
  const chatChains = new Map<string, Promise<void>>();
  // Epoch registry backing interrupt / `/stop` backlog flushes (#301). The
  // `.then()` callbacks queued on `chatChains` above cannot be un-attached, so
  // superseded ones are neutered by bumping this conversation's epoch — see
  // src/channels/core/backlog.ts.
  const backlog = new ConversationBacklog();
  // Set of every in-flight worker promise — drained at shutdown / oneShot.
  const inFlight = new Set<Promise<void>>();

  // Recent-outbound correlation map for emoji reactions: a `message_reaction`
  // update names the reacted-to message by id only, so we remember each sent
  // message's id→text here (populated by the transport's outbound recorder) and
  // look it up when a reaction arrives. Best-effort, in-memory, bounded.
  const recentOutbound = new RecentOutbound();
  input.transport.setOutboundRecorder?.((conversationId, messageId, text) => {
    recentOutbound.record(conversationId, messageId, text);
  });

  // Per-chat group routing state (last-addressed bot + recent-message
  // buffer). Only touched for group/supergroup chats; DMs never key in.
  const groupChats = new Map<string, GroupChatState>();
  // This bot's own addressing token in groups is its persona name, which
  // must appear in the configured group_persona_names list (shared verbatim
  // across every bot in the group). Native @mentions route through the same
  // name matcher because a persona name embedded in the @username — "robbie"
  // in "@robbie_agh_bot" — matches on letter boundaries. The getMe @username
  // (botUsername, below) is used ONLY to strip the mention from dispatched
  // text, never for routing, so all bots decide from the same shared signal.
  const selfName = input.persona;
  const groupPersonaNames = (() => {
    const configured = tg.groupPersonaNames ?? [];
    // Always include our own persona name so a single-bot group works with
    // zero config; dedup case-insensitively, preserve configured order.
    const merged = [...configured];
    if (!merged.some((n) => n.toLowerCase() === selfName.toLowerCase())) {
      merged.push(selfName);
    }
    return merged;
  })();

  if (allowedSet.size === 0) {
    log.warn(
      "telegram: no allowed_user_ids configured — anyone who DMs the bot is answered",
    );
  }

  // One-time startup handshake (best-effort, never blocks the loop):
  //   1. getMe → learn our own @username so group messages that address
  //      us by mention can have the "@bot" stripped before dispatch.
  //   2. setMyCommands → register the real command menu, overwriting any
  //      ghost commands a human left in BotFather (e.g. /activation).
  // Both are wrapped so a transient Telegram hiccup at boot can't keep
  // the listener out of its poll loop.
  let botUsername: string | undefined;
  try {
    const me = await input.transport.getMe?.();
    if (me?.ok) {
      botUsername = me.username;
      log.info("telegram: identified self", {
        username: botUsername,
        persona: input.persona,
      });
    }
  } catch (e) {
    log.warn("telegram: getMe failed at startup", {
      error: (e as Error).message,
    });
  }
  try {
    if (input.transport.setMyCommands) {
      await input.transport.setMyCommands(TELEGRAM_BOT_COMMANDS);
      log.info("telegram: registered command menu", {
        count: TELEGRAM_BOT_COMMANDS.length,
        persona: input.persona,
      });
    }
  } catch (e) {
    log.warn("telegram: setMyCommands failed at startup", {
      error: (e as Error).message,
    });
  }

  let offset = 0;

  // Hold notices into the owner's open groups (#768): a count only, sent out
  // of band (never a turn), and a closed group just misses it.
  const holdRelay = new HoldThreadRelay(input.agentDir);
  const stopHoldRelay = input.oneShot
    ? () => {}
    : startHoldRelay(
        holdRelay,
        (chatId, notices) =>
          input.transport.sendMessage(chatId, groupHoldLine(holdCount(notices))),
        input.holdRelayPollMs,
      );

  try {
    do {
      if (input.signal?.aborted) return;

      const { updates, reactions, nextOffset } = await input.transport.getUpdates(
        offset,
        tg.pollTimeoutS,
        input.signal,
      );
      // DELIBERATE DESIGN CHOICE — at-most-once delivery, not at-least-once.
      //
      // We advance the offset HERE, before the loop below enqueues per-chat
      // turns fire-and-forget. The next getUpdates therefore acks these updates
      // to Telegram even though their turns may still be in flight. A crash or
      // SIGTERM with turns unfinished will drop those messages: Telegram
      // considers them delivered and they are never reprocessed.
      //
      // This is intentional and is the RIGHT trade-off for this product. A
      // phantom is a conversational agent, not a durable task queue. Users are
      // mid-conversation with their agent — they are not submitting jobs to a
      // waterfall worklist that must each be guaranteed to run exactly once.
      // What matters here is concurrency and responsiveness: advancing the
      // offset immediately lets us poll the next batch and fan messages out to
      // independent per-chat turns without serializing the whole bot behind the
      // slowest in-flight turn. Blocking the poller until every turn durably
      // completed — or building a persistent inbox / ack-watermark + dedup
      // layer to get true at-least-once — would buy crash-replay of the rare
      // dropped message at the cost of the snappy, concurrent, fire-and-forget
      // experience that defines the agent. We choose the experience.
      //
      // In the worst case (process dies mid-turn) a user re-sends "you there?"
      // and the conversation continues. That is an acceptable, calculated loss.
      // Do NOT "fix" this by moving the offset advance below the loop or gating
      // it on turn completion without first re-litigating this trade-off.
      offset = nextOffset;

      // EMOJI REACTIONS (wake-but-silent). A reaction is CONTEXT, not a reply
      // trigger: it wakes a lean background turn that records what the reaction
      // means and stays silent unless something genuinely material warrants a
      // message (see core/reactions.ts). Runs off the per-chat serial chain —
      // reactions are rare and low-stakes, so they don't interrupt or queue
      // behind live message turns — but is still tracked in `inFlight` so
      // shutdown / oneShot drains it. Gated to allow-listed PRINCIPALS only:
      // the turn writes memory (the capture), so an unauthenticated open-bot
      // reaction must not run it (fail closed).
      for (const reaction of reactions) {
        if (input.signal?.aborted) return;
        const principalAuthenticated =
          allowedSet.size > 0 && allowedSet.has(Number(reaction.senderId));
        if (!principalAuthenticated) {
          log.info("telegram: ignoring reaction from non-principal", {
            fromUserId: reaction.senderId,
            fromUsername: reaction.fromUsername,
            persona: input.persona,
          });
          continue;
        }
        const conversationKey = `telegram:${reaction.conversationId}`;
        const targetText = recentOutbound.lookup(
          reaction.conversationId,
          reaction.targetMessageId,
        );
        log.info("telegram: incoming reaction", {
          chatId: reaction.conversationId,
          fromUserId: reaction.senderId,
          emoji: reaction.emoji,
          action: reaction.action,
          correlated: Boolean(targetText),
          persona: input.persona,
        });
        const tracked = runReactionTurn({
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
          // Reaction from an allow-listed principal → trusted, so the memory
          // capture may write. runReactionTurn skips the threat screen for it.
          trusted: true,
          send: (text) =>
            input.transport.sendMessage(reaction.conversationId, text),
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
        })
          // runReactionTurn never rejects (it catches internally), but settle
          // defensively either way so a stray throw can't tear down the pool.
          .then(
            () => {},
            (e: unknown) =>
              log.warn("telegram: reaction turn threw", {
                error: (e as Error).message,
              }),
          )
          .finally(() => {
            inFlight.delete(tracked);
          });
        inFlight.add(tracked);
      }

      for (const msg of updates) {
        if (input.signal?.aborted) return;

        if (!checkAllowed(msg.senderId)) {
          log.info("telegram: rejecting unauthorized user", {
            fromUserId: msg.senderId,
            fromUsername: msg.fromUsername,
          });
          continue;
        }

        // Security perimeter: this sender is a PRINCIPAL only if explicitly
        // allow-listed. An empty allowlist means "open bot" (anyone can DM) —
        // that is NOT an authenticated principal, so trust stays false and
        // the system fails closed. `checkAllowed` (which lets the empty case
        // through for *answering*) is deliberately NOT reused here: answering
        // an open bot is fine; granting it authority is not. This one value
        // gates BOTH the slash-command path below and the turn's `trusted`
        // flag, so the two can never disagree about who the owner is.
        const principalAuthenticated =
          allowedSet.size > 0 && allowedSet.has(Number(msg.senderId));

        const isVoice = Boolean(msg.voice);
        log.info("telegram: incoming", {
          chatId: msg.conversationId,
          fromUserId: msg.senderId,
          fromUsername: msg.fromUsername,
          textLength: msg.text.length,
          persona: input.persona,
          voice: isVoice,
          voiceDurationS: msg.voice?.durationS,
          attachment: msg.attachment
            ? {
                kind: msg.attachment.kind,
                fileName: msg.attachment.fileName,
                fileSize: msg.attachment.fileSize,
                mimeType: msg.attachment.mimeType,
              }
            : undefined,
          captionLength: msg.caption?.length,
        });

        const isGroupChat =
          msg.chatType === "group" || msg.chatType === "supergroup";
        // A group the owner is active in is an open thread for hold notices
        // (#768). DMs are not: notify already reached the owner's DM.
        if (isGroupChat && principalAuthenticated) holdRelay.touch(msg.conversationId);

        // Slash commands: handled INLINE so they bypass the per-chat queue
        // and any in-flight turn. Voice messages are never slash commands
        // (the body is empty until STT runs, by which point we've already
        // committed to the LLM path).
        //
        // Slash commands are PRIVILEGED. The shared dispatcher refuses them
        // for a non-principal (returns null, see `principalAuthenticated` on
        // SlashCommandContext), so on an open bot a stranger's "/…" line
        // falls through to the ordinary UNTRUSTED (screened) turn below.
        if (!isVoice && msg.text.startsWith("/")) {
          // Group addressing applies to slash commands too. With privacy
          // mode off, EVERY bot in the group receives the command, so an
          // ungated /reset, /stop, /restart would fan out and act on every
          // bot at once. Decide eligibility the same way we gate normal
          // messages, but using the slash-specific `@BotName` target:
          //   - `/cmd@thisbot`   → only this bot acts.
          //   - `/cmd@otherbot`  → another bot's command; stay silent.
          //   - `/cmd` (no @)    → only the bot the thread is currently
          //                        with acts (sticky). If nobody is sticky
          //                        yet, stay silent — the user can target a
          //                        bot explicitly with `/cmd@botname`.
          // (DMs skip all of this; isGroupChat is false there.)
          if (isGroupChat) {
            const target = slashCommandTarget(msg.text);
            if (target) {
              if (
                !botUsername ||
                target.toLowerCase() !== botUsername.toLowerCase()
              ) {
                log.info("telegram: slash for another bot — ignoring", {
                  chatId: msg.conversationId,
                  persona: input.persona,
                  target,
                });
                continue;
              }
            } else {
              const sticky = (
                groupChats.get(msg.conversationId)?.lastAddressed ?? []
              ).some((n) => n.toLowerCase() === selfName.toLowerCase());
              if (!sticky) {
                log.info("telegram: untargeted group slash, not sticky — ignoring", {
                  chatId: msg.conversationId,
                  persona: input.persona,
                });
                continue;
              }
            }
          }
          const result = await handleSlashCommand(msg.text, {
            chatId: msg.conversationId,
            persona: input.persona,
            principalAuthenticated,
            conversation: `telegram:${msg.conversationId}`,
            memory: input.memory,
            harnesses,
            startedAt: serverStartedAt,
            activeTurn: activeTurns.get(msg.conversationId),
            config: input.config,
            runningPersonas: input.runningPersonas,
            lifecycleAccounts: input.lifecycleAccounts,
            serviceControl: input.serviceControl,
            botUsername,
            phantomchatNpub,
            // /stop flushes the same per-chat backlog an interrupt does, and
            // reports the count back to the user.
            flushBacklog: () => backlog.flush(msg.conversationId, "stop"),
          });
          if (result) {
            try {
              await input.transport.sendMessage(msg.conversationId, result.reply);
            } catch (e) {
              log.error("telegram: slash reply send failed", {
                error: (e as Error).message,
                chatId: msg.conversationId,
              });
            }
            // afterSend runs strictly after sendMessage so heads-up
            // text lands before any side-effect that could kill us
            // (used by /update and /restart to trigger systemctl
            // restart). Before firing it, ack the current offset to
            // Telegram so a SIGTERM mid-restart doesn't leave the just-
            // handled command on the wire — without this, the next
            // process's long-poll re-delivers the same /restart and
            // the user gets two restarts from one tap. Ack is best-
            // effort: failures are logged inside ackUpdates and we
            // proceed regardless.
            if (result.afterSend) {
              await input.transport.ackUpdates(offset);
              try {
                await result.afterSend();
              } catch (e) {
                log.error("telegram: slash afterSend failed", {
                  error: (e as Error).message,
                  chatId: msg.conversationId,
                });
              }
            }
            continue;
          }
          // Unrecognized /command — fall through to the LLM.
        }

        // Group reply gate. In a group/supergroup, privacy mode is OFF so
        // we receive every human message — but we must only SPEAK when
        // addressed (by name) or when we're the bot the thread is currently
        // with. Messages aimed at another bot are still buffered (for later
        // context) but produce no reply. DMs skip this entirely.
        let groupContext: string | undefined;
        if (isGroupChat) {
          const state = groupChats.get(msg.conversationId) ?? {
            lastAddressed: [],
            buffer: [],
          };
          const matchText = [msg.text, msg.caption]
            .filter((s): s is string => Boolean(s && s.length > 0))
            .join(" ");
          // Routing is driven ONLY by the shared, identically-configured
          // persona-name list — never by this bot's own @username, which the
          // other bots cannot see. Letting a self-only username match change
          // the decision diverges state across bots: the addressed bot would
          // flip its lastAddressed while everyone else kept theirs, so a
          // previously-sticky bot keeps answering too and both answer every
          // no-name follow-up. The name matcher already catches @mentions
          // whose username embeds the persona name — "robbie" inside
          // "@robbie_agh_bot" matches on letter boundaries — so usernames
          // that follow that convention route correctly AND consistently for
          // every bot. (See the groupPersonaNames docs in config.ts.)
          const matched = matchPersonaNames(matchText, groupPersonaNames);
          const decision = decideGroupReply({
            self: selfName,
            matched,
            lastAddressed: state.lastAddressed,
          });
          state.lastAddressed = decision.nextLastAddressed;

          // What to retain in the rolling buffer for context catch-up.
          // Text messages keep their words; voice/attachments keep a label
          // so the thread reads coherently even where we have no transcript.
          const bufText =
            msg.text.trim().length > 0
              ? msg.text.trim()
              : (msg.caption?.trim() ||
                (msg.voice
                  ? "[voice message]"
                  : msg.attachment
                    ? `[${msg.attachment.kind}]`
                    : ""));
          const fromLabel = msg.fromUsername
            ? `@${msg.fromUsername}`
            : String(msg.senderId);

          if (!decision.reply) {
            if (bufText.length > 0) {
              state.buffer.push({
                from: fromLabel,
                text: bufText,
                delivered: false,
              });
            }
            while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
            groupChats.set(msg.conversationId, state);
            log.info("telegram: group message not for this bot — staying quiet", {
              chatId: msg.conversationId,
              persona: input.persona,
              matched,
              lastAddressed: state.lastAddressed,
            });
            continue;
          }

          // We're replying: hand the harness any messages we observed but
          // never answered as a context preamble, then mark the buffer
          // delivered and record this turn.
          const undelivered = state.buffer.filter((e) => !e.delivered);
          groupContext = formatGroupContext(undelivered) || undefined;
          for (const e of state.buffer) e.delivered = true;
          if (bufText.length > 0) {
            state.buffer.push({
              from: fromLabel,
              text: bufText,
              delivered: true,
            });
          }
          while (state.buffer.length > GROUP_BUFFER_MAX) state.buffer.shift();
          groupChats.set(msg.conversationId, state);
        }

        // Regular message. If a turn is already in flight for this
        // chat, abort it — the user typing again means "pay attention
        // to this instead." The aborted turn returns silently via the
        // wasAborted path; only the new turn's reply lands. Same UX
        // as Claude Code's "type to interrupt." The new task still
        // chains off `prev` (the aborted turn's worker promise) so
        // the harness's process group has time to clean up before we
        // spawn the next subprocess.
        //
        // The interrupt also discards this chat's PENDING BACKLOG — messages
        // the user queued behind the running turn that have not started yet
        // (#301). "Pay attention to this instead" has to mean the whole
        // superseded queue, not just the one turn in flight; otherwise the bot
        // works through stale instructions one by one after the interrupt.
        // This is deliberately SILENT: no notice to the user about what was
        // dropped (that is `/stop`'s job) — just an info log.
        //
        // Gated on there actually being an active turn, which is what makes
        // this an *interrupt*. With nothing running, several messages arriving
        // together are just a multi-line thought and must all be answered.
        const active = activeTurns.get(msg.conversationId);
        if (active) {
          const dropped = backlog.flush(msg.conversationId, "interrupt");
          log.info("telegram: new message — interrupting active turn", {
            chatId: msg.conversationId,
            elapsedS: (
              (Date.now() - active.startTime) / 1000
            ).toFixed(1),
            droppedQueued: dropped,
          });
          active.controller.abort("interrupt");
        }

        // Enqueue onto this chat's serial chain.
        // Convert prior rejection to resolution so a thrown
        // processChatMessage doesn't wedge the per-chat queue (GitHub #135).
        const prev = (chatChains.get(msg.conversationId) ?? Promise.resolve()).catch(
          () => {},
        );
        // Captured synchronously, BEFORE the callback is attached: this is the
        // generation the task belongs to. If an interrupt or /stop bumps the
        // epoch before the task gets to run, `claim` returns false below and
        // the task evaporates instead of executing superseded work.
        const epoch = backlog.enqueue(msg.conversationId);
        const next = prev.then(async () => {
          // Superseded by an interrupt or /stop while we sat in the queue —
          // drop the message on the floor without running it.
          if (!backlog.claim(msg.conversationId, epoch)) return;
          await processChatMessage(msg, {
            input,
            harnesses,
            activeTurns,
            botUsername,
            groupContext,
            isGroupChat,
            // Security perimeter: TRUSTED only for an allow-listed principal
            // (computed once above, shared with the slash gate).
            principalAuthenticated,
          });
        });
        // Detach completed entries so the maps don't leak.
        const tracked = next.finally(() => {
          if (chatChains.get(msg.conversationId) === tracked) {
            chatChains.delete(msg.conversationId);
            // We are the settled tail: nothing is queued behind us for this
            // conversation, so drop its backlog slot too. `release` is a no-op
            // if anything is still pending, so this can't strand a live epoch.
            backlog.release(msg.conversationId);
          }
          inFlight.delete(tracked);
        });
        chatChains.set(msg.conversationId, tracked);
        inFlight.add(tracked);
      }
    } while (!input.oneShot);
  } finally {
    stopHoldRelay();
    // Drain pending workers so tests can assert on transport state, and
    // production shutdowns don't leave zombie subprocesses behind.
    if (inFlight.size > 0) {
      await Promise.allSettled([...inFlight]);
    }
  }
}

/** Thrown when the STT download+transcribe step exceeds its time budget. */
class SttTimeoutError extends Error {
  constructor(ms: number) {
    super(`STT step exceeded ${ms}ms budget`);
    this.name = "SttTimeoutError";
  }
}

/**
 * Race `p` against a timer. If the timer wins, reject with SttTimeoutError so
 * the caller's catch can recover and the per-chat queue advances (GitHub
 * #135). We cannot cancel the underlying request — the transport exposes no
 * AbortSignal — so the orphaned promise is left to settle on its own; the
 * point is that the *queue* no longer waits on it.
 */
function withTimeout<T>(p: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new SttTimeoutError(ms)), ms);
  });
  return Promise.race([p, timeout]).finally(() => clearTimeout(timer));
}

/**
 * Process one (non-slash) message: STT if voice, run the harness chain,
 * send the reply. Stays self-contained so the polling loop can fire-and-
 * track via Promise.allSettled at shutdown.
 */
async function processChatMessage(
  msg: TelegramMessage,
  ctx: {
    input: RunTelegramServerInput;
    harnesses: Harness[];
    activeTurns: Map<string, ActiveTurnHandle>;
    /** Our own @username (from startup getMe), used to strip the
     *  addressing mention from group messages. Undefined if getMe
     *  failed — stripping then no-ops. */
    botUsername?: string;
    /** Recent group messages this bot observed but didn't answer,
     *  pre-rendered as a context preamble. Prepended to the user text so
     *  the harness has the thread it stayed quiet through. */
    groupContext?: string;
    /** True when the originating chat is a group or supergroup. Flows to
     *  runTurn as `replyAudience: "shared"` so persona-private context
     *  (pending digests) is not injected into a prompt whose reply is
     *  visible to every group member. False (or absent) for 1:1 DMs. */
    isGroupChat?: boolean;
    /** Security-perimeter provenance: true only when the sender is an
     *  explicitly allow-listed principal. Flows to runTurn as `trusted`,
     *  which gates command-vs-data framing in the prompt AND the
     *  PHANTOMBOT_TRUST env token that lets `phantombot security` write
     *  rules. Defaults false (fail closed) for the open-bot case. */
    principalAuthenticated?: boolean;
  },
): Promise<void> {
  const { input, harnesses, activeTurns } = ctx;
  const startedAt = Date.now();
  const isVoice = Boolean(msg.voice);

  // Group addressing: in a group/supergroup the only way a message
  // reaches us under Telegram privacy mode is by mentioning our
  // @username (or replying to us). Strip that mention so the harness
  // sees the user's actual words — "@robbie_agh_bot deploy now" becomes
  // "deploy now". Applied to both the text and any media caption, before
  // STT/attachment handling rewrites msg.text. DMs are never touched
  // (you don't @-address a bot in its own DM), and with privacy OFF the
  // strip is still correct for the mentions that do carry it.
  if (
    (msg.chatType === "group" || msg.chatType === "supergroup") &&
    ctx.botUsername
  ) {
    if (msg.text.length > 0) {
      msg.text = stripBotMention(msg.text, ctx.botUsername);
    }
    if (msg.caption) {
      msg.caption = stripBotMention(msg.caption, ctx.botUsername);
    }
  }

  // For voice messages: download → transcribe → use the transcript as
  // the user message before invoking the harness.
  if (isVoice && msg.voice) {
    const stt = await sttSupport(input.config);
    if (!stt.ok) {
      await input.transport.sendMessage(
        msg.conversationId,
        voiceUnavailableMessage(stt),
      );
      return;
    }
    const fileId = msg.voice.fileId;
    try {
      // Bound the whole download+transcribe step. A hung request here would
      // otherwise never settle, stalling every later message in this chat's
      // serial queue forever — the wedge in GitHub #135.
      const r = await withTimeout(
        (async () => {
          const file = await input.transport.downloadFile(fileId);
          return transcribe(input.config, file.data, file.mime);
        })(),
        input.config.voice.sttTimeoutMs ?? DEFAULT_STT_TIMEOUT_MS,
      );
      if (!r.ok) {
        log.error("telegram: STT failed", {
          error: r.error,
          persona: input.persona,
          chatId: msg.conversationId,
        });
        try {
          await input.transport.sendMessage(
            msg.conversationId,
            "🎙️ I couldn’t make out that voice note — the audio may be unclear or too quiet. Please try again, or type your message.",
          );
        } catch (sendErr) {
          log.warn("telegram: STT failure notice send failed", {
            error: (sendErr as Error).message,
            chatId: msg.conversationId,
          });
        }
        return;
      }
      msg.text = r.text;
      log.info("telegram: STT ok", {
        chatId: msg.conversationId,
        persona: input.persona,
        transcriptChars: r.text.length,
      });
    } catch (e) {
      log.error("telegram: STT pipeline error", {
        error: (e as Error).message,
        persona: input.persona,
        chatId: msg.conversationId,
      });
      try {
        await input.transport.sendMessage(
          msg.conversationId,
          "⚠️ Something went wrong processing that voice note. Please try again in a moment, or type your message.",
        );
      } catch (sendErr) {
        log.warn("telegram: STT failure notice send failed", {
          error: (sendErr as Error).message,
          chatId: msg.conversationId,
        });
      }
      return;
    }
  }

  // Non-voice attachment: download to per-chat inbox, then rewrite the
  // user-facing text to "<caption>\n\n[attached: <abs-path>]". The
  // harness decides what to do with the file — read, ignore, ask. We
  // never inspect or transform contents.
  if (msg.attachment) {
    const att = msg.attachment;
    let savedPath: string | undefined;
    let oversizeBytes: number | undefined;
    let downloadError: string | undefined;

    if (
      att.fileSize !== undefined &&
      att.fileSize > TELEGRAM_BOT_DOWNLOAD_CAP_BYTES
    ) {
      oversizeBytes = att.fileSize;
      log.warn("telegram: attachment over bot-API cap, not downloading", {
        chatId: msg.conversationId,
        kind: att.kind,
        fileName: att.fileName,
        fileSize: att.fileSize,
      });
    } else {
      try {
        const dir = inboxDir(msg.conversationId);
        await mkdir(dir, { recursive: true });
        // basename strips any path separators or "../" climbs from
        // Telegram's user-controlled file_name field — without this,
        // a sender with file_name="../../etc/passwd" could write
        // outside the inbox dir.
        const path = join(dir, `${msg.updateId}-${basename(att.fileName)}`);
        const file = await input.transport.downloadFile(att.fileId);
        await writeFile(path, file.data);
        savedPath = path;
        log.info("telegram: attachment saved", {
          chatId: msg.conversationId,
          kind: att.kind,
          path,
          bytes: file.data.byteLength,
          mime: file.mime,
        });
      } catch (e) {
        downloadError = (e as Error).message;
        log.error("telegram: attachment download failed", {
          chatId: msg.conversationId,
          kind: att.kind,
          fileName: att.fileName,
          error: downloadError,
        });
      }
    }

    msg.text = formatAttachmentUserText({
      caption: msg.caption,
      attachment: att,
      savedPath,
      oversizeBytes,
      downloadError,
    });
  }

  // Reply-modality routing.
  //
  //   default       — mirror the input modality (voice-in → voice-out,
  //                   text-in → text-out)
  //   model override — the harness may call `phantombot reply-mode text|voice`
  //                   when the user asks to change wire format. That persists
  //                   for this persona+conversation while the chat remains
  //                   active, then expires after 10 minutes of idle time.
  //
  // We deliberately do NOT regex-scan the user's message for English phrases.
  // Natural-language interpretation belongs to the model; deterministic state
  // enforcement belongs here.
  const conversationKey = `telegram:${msg.conversationId}`;
  let modalityOverride = await touchReplyModeOverride({
    persona: input.persona,
    conversation: conversationKey,
    ttlMs: DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
  });
  // Resolved ONCE per turn, not per call: the key now comes from the persona's
  // vault (an async read), and the provider config cannot change mid-turn. The
  // closure below is re-evaluated whenever the reply-mode override changes, so
  // it must stay synchronous.
  const ttsAvailable = await ttsSupported(input.config);
  const resolveWillReplyWithVoice = (override: ReplyMode | undefined) => {
    const wantsVoiceReply =
      override === "voice" ? true : override === "text" ? false : isVoice;
    return wantsVoiceReply && ttsAvailable;
  };
  let willReplyWithVoice = resolveWillReplyWithVoice(modalityOverride);

  // Forward `reply_to_message` context AFTER modality detection so quoted
  // context never affects the current turn's wire-format routing. We mutate
  // `msg.text` so both the harness call and the
  // interrupted-pair persistence (further down) see the same envelope.
  if (msg.replyTo) {
    const prefix = formatReplyToContext(msg.replyTo);
    msg.text = msg.text.length > 0 ? `${prefix}\n\n${msg.text}` : prefix;
  }
  // Group catch-up context goes at the very top, above any reply-quote, so
  // the harness reads the room before the specific turn it's answering.
  if (ctx.groupContext) {
    msg.text =
      msg.text.length > 0
        ? `${ctx.groupContext}\n\n${msg.text}`
        : ctx.groupContext;
  }
  const sendStatus = () =>
    willReplyWithVoice
      ? input.transport.sendRecording(msg.conversationId)
      : input.transport.sendTyping(msg.conversationId);
  const streaming = input.config.telegramStreaming ?? DEFAULT_TELEGRAM_STREAMING;
  const segmenterOptions = segmenterOptionsFor(streaming);

  // Indicator policy: refresh on EVERY harness chunk (text, heartbeat,
  // progress). When chunks stop, the indicator naturally expires after
  // ~5s — that vanishing IS the user-visible "harness has gone silent /
  // possibly frozen" signal. One exception: during tool execution,
  // A harness may emit zero events (potentially for minutes), which would
  // make the indicator expire and look frozen. For that gap we run a
  // background refresh timer (startToolRefresh / stopToolRefresh). The
  // throttle just prevents stream-json bursts from hitting Telegram's
  // per-bot rate cap.
  const throttleMs = input.typingThrottleMs ?? 2000;
  let lastSendStatusAt = 0;
  const refreshIndicator = () => {
    const now = Date.now();
    if (now - lastSendStatusAt < throttleMs) return;
    lastSendStatusAt = now;
    void sendStatus();
  };

  // Background typing/recording indicator keepalive. Covers the silent gaps
  // where a harness emits NO chunks and Telegram's chat-action would expire
  // after ~5s: (1) turn start → first chunk (a model reasoning without
  // streaming deltas — pi on an OpenRouter model, or the claude→pi rate-limit
  // failover — sends nothing until its first token), and (2) tool execution
  // (a harness emits zero events while a tool runs). Armed at turn start and
  // on each `progress`; disarmed on the next `text`/`heartbeat`/`done`/
  // `error`/`finally`. See `createIndicatorKeepalive` for the semantics.
  const indicatorKeepalive = createIndicatorKeepalive(
    () => {
      refreshIndicator();
      void narration.flush();
    },
    Math.min(1000, streaming.narrationFlushMs),
  );
  const startIndicatorKeepalive = () => indicatorKeepalive.start();
  const stopIndicatorKeepalive = () => indicatorKeepalive.stop();

  // Initial nudge so the user sees "typing…" the moment we start working,
  // before the first chunk lands. Emitted as a robust double-pulse (immediate
  // + one short re-emit) so a cold-relay drop of the first ephemeral tick on
  // PhantomChat can't leave a fast turn with no indicator at all. Each pulse
  // updates the throttle clock so the per-chunk refresh stays correctly spaced.
  const cancelOpeningIndicator = emitOpeningIndicator(() => {
    lastSendStatusAt = Date.now();
    void sendStatus();
  });

  // Register the AbortController so /stop can find us.
  const controller = new AbortController();
  const turnHandle: ActiveTurnHandle = {
    controller,
    startTime: startedAt,
  };
  activeTurns.set(msg.conversationId, turnHandle);

  // Streaming accumulators.
  //
  //   streamedReply       — running sum of `text` chunks seen so far
  //   consumedReplyChars  — prefix length already delivered as final text OR
  //                         classified as narration and intentionally removed
  //                         from the final answer
  //   narration           — coalesces classified progress text and flushes it
  //                         on a clock (see core/streaming.ts)
  //   finalSegmenter      — markdown-aware live splitter for candidate final
  //                         answer text
  //   finalReply          — set on the `done` chunk; authoritative full text
  //
  // Voice-out skips text streaming entirely; it is split into short voice
  // clips after the full reply is known.
  let streamedReply = "";
  let consumedReplyChars = 0;
  // streamedReply.length at each tool boundary, so a voice-out turn can speak
  // only the answer and not the pre-tool narration (resolveSpokenReply).
  const toolBoundaries: number[] = [];
  let narrationBubblesSent = 0;
  let finalSegmenter = new StreamSegmenter(segmenterOptions);
  let finalCandidateText = "";
  let finalCandidateSentChars = 0;
  let finalBubblesSent = 0;
  let finalReply: string | undefined;
  let requestedReplyMode: ReplyModeRequest | undefined;
  let errored: string | undefined;
  let progressCount = 0;
  let chosenHarness: string | undefined;

  const sendTextSegment = async (
    text: string,
    kind: "narration" | "final" | "error",
  ) => {
    // No channel served here can draw an OpenUI card (PhantomChat has its own
    // server), so a card the model wrote anyway goes out as its summary.
    text = stripOpenUiCards(text);
    if (text.trim().length === 0) return;
    // A bubble with no letters or digits ("⚡", "👍") is a sign-off, not an
    // answer. It reaches here as the streamed leftover: the splitter cut the
    // real bubble at a sentence boundary and PUBLISHED it, so there is nothing
    // left to merge into — suppress it instead.
    //
    // Gate on FINAL bubbles only. Narration ("Restarting the service now…")
    // is not an answer, so it must never license suppressing one: if the
    // model's entire reply is "👍", that emoji IS the answer and has to ship
    // even though narration already went out. An orphaned sign-off always
    // trails a published *final* bubble, so this still catches every one.
    if (!hasTextSubstance(text) && finalBubblesSent > 0) {
      return;
    }
    try {
      await input.transport.sendMessage(msg.conversationId, text);
      if (kind === "narration") narrationBubblesSent++;
      if (kind === "final") finalBubblesSent++;
    } catch (e) {
      log.warn(`telegram: ${kind} send failed`, {
        error: (e as Error).message,
        chatId: msg.conversationId,
      });
    }
    refreshIndicator();
  };

  const sendFinalSegments = async (text: string) => {
    const segments = splitIntoSegments(text, segmenterOptions);
    for (let i = 0; i < segments.length; i++) {
      await sendTextSegment(segments[i]!, "final");
      if (i < segments.length - 1 && streaming.bubbleDelayMs > 0) {
        await sleep(streaming.bubbleDelayMs);
      }
    }
  };

  const resetFinalCandidate = () => {
    finalSegmenter = new StreamSegmenter(segmenterOptions);
    finalCandidateText = "";
    finalCandidateSentChars = 0;
  };

  // /chattiness gate: does this conversation want interim progress bubbles?
  // Per-conversation override wins; absent, the config default decides. Resolved
  // once per turn — a mid-turn toggle takes effect on the next message, matching
  // the sticky semantics. Suppresses ONLY narration; the final reply and error
  // paths are untouched.
  //
  // NOTE(dedup): the shared pieces of this loop (segmenter options, the
  // narration buffer/flush controller, the streamed-suffix reconciliation) live
  // in core/streaming.ts and are used by both this file and
  // src/channels/phantomchat/server.ts. The surrounding orchestration is still
  // mirrored on purpose — the two channels diverge in transport addressing and
  // Telegram's failure-handling; see issue #245 (Tier B, not planned).
  const narrationEnabled = await resolveNarrationEnabled({
    persona: input.persona,
    conversation: conversationKey,
    configDefault: input.config.chattiness ?? DEFAULT_CHATTINESS,
  });

  // Coalesce progress narration and flush it on a clock (see core/streaming.ts).
  // Tool boundaries `append()` the preceding un-sent text; `flush()` decides
  // when it becomes a bubble. `suppress` mirrors the old `if (willReplyWithVoice)
  // return` guard: voice-out synthesizes once at the end, so interim narration
  // would just lengthen the spoken output.
  const narration = createNarrationController({
    streaming,
    enabled: narrationEnabled,
    send: (text) => sendTextSegment(text, "narration"),
    suppress: () => willReplyWithVoice,
  });

  // Mechanical capture nudge: every CAPTURE_NUDGE_INTERVAL user turns
  // without a `memory capture`, append a reminder to the system-prompt
  // suffix. Only for real `telegram:*` conversations — never tick:/system:.
  // runTurn appends this incoming message to `turns` only AFTER the turn,
  // so we count prior user turns + 1 to land the nudge on the Nth turn.
  let captureNudge: string | undefined;
  if (conversationKey.startsWith("telegram:")) {
    captureNudge = await captureNudgeForTurn(
      input.memory,
      input.persona,
      conversationKey,
    );
  }

  try {
    // Arm the indicator keepalive for the initial silent gap. A harness that
    // reasons without streaming thinking deltas (pi on an OpenRouter model, or
    // the claude→pi rate-limit failover) emits nothing until its first chunk;
    // without this the dots vanish after ~5s and the turn looks frozen. The
    // first chunk (text/heartbeat/progress) disarms or re-arms it below.
    startIndicatorKeepalive();
    for await (const chunk of runTurn({
      persona: input.persona,
      conversation: conversationKey,
      userMessage: msg.text,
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
      signal: controller.signal,
      // Security perimeter: the ONLY place `trusted: true` originates.
      // True iff the sender is an allow-listed principal (see the
      // principalAuthenticated computation at the dispatch call site).
      trusted: ctx.principalAuthenticated === true,
      // Audience: a group/supergroup reply is visible to every member, so
      // persona-private state (pending digests) must neither be injected
      // nor consumed here — it stays pending for the principal's next 1:1.
      replyAudience: ctx.isGroupChat ? "shared" : "private",
      // Threat screen for the untrusted case (open bot / non-allowlisted
      // sender). runTurn only consults this when trusted !== true, so an
      // allow-listed principal is never screened. The judge runs as the
      // narrowed persona on the chain's primary harness; if the chain has
      // none, the screener holds (issue #663). `input.memory` is passed so a HOLD can
      // write the held episode into the principal's telegram conversation
      // (the grounding write — see orchestrator/screen.ts recordHeld).
      screen: makeScreener(
        input.config,
        input.persona,
        conversationKey,
        harnesses,
        input.memory,
      ),
      // Instinct layer: auto-retrieve relevant memory/kb for this message.
      // makeRetriever returns undefined when retrieval is disabled in
      // config, in which case runTurn skips it entirely.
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
      // Durable facts — READ half: plain SQL pull of the top standing facts
      // for this conversation, injected into the prompt. No model call.
      pullFacts: makeDurableFactPuller(
        input.config,
        input.persona,
        conversationKey,
        input.memory,
      ),
      // Durable facts — WRITE half: extract at the eviction cliff, out of
      // band. runTurn fires this NOT-awaited after persisting, so the temp-0
      // extraction pass on the primary harness never delays the reply.
      extractFacts: makeFactExtractor(
        input.config,
        input.persona,
        conversationKey,
        input.memory,
        harnesses,
        input.agentDir,
      ),
      // Channel-layer prompt suffix:
      //   - Always: CHAT_REPLY_INSTRUCTION — short conversational
      //     replies + plan-then-confirm before long jobs (git/build/
      //     deploy or anything that would spawn more than one tool call).
      //   - Voice-out: stack VOICE_REPLY_INSTRUCTION on top — stricter
      //     1-3 sentence limit and no markdown so TTS doesn't read out
      //     headers/bullets.
      //   - Language: NOT here. REPLY_LANGUAGE_INSTRUCTION is pushed by
      //     the orchestrator as the last overlay on every turn (#580), so
      //     it is one copy, in the freshest position, for every entry
      //     point rather than just the two chat channels.
      // Living at the channel layer (not in persona files) keeps these
      // rules from leaking into CLI/nightly turns, where verbosity is
      // fine and the user isn't on a phone.
      // The mechanical capture nudge (when due) stacks last so it is
      // the freshest standing instruction the harness sees this turn —
      // exactly the salience boost weak harnesses need.
      systemPromptSuffix: [
        willReplyWithVoice
          ? `${CHAT_REPLY_INSTRUCTION}\n\n${VOICE_REPLY_INSTRUCTION}`
          : CHAT_REPLY_INSTRUCTION,
        captureNudge,
      ]
        .filter(Boolean)
        .join("\n\n"),
      // Pre-tool narration: ON for text-out (the user sees streamed
      // text as it lands, so a "checking your calendar..." sentence
      // before a tool call usefully fills the silence). OFF for
      // voice-out: the reply is synthesized after the full response is
      // known, so narration would just lengthen the spoken output
      // without helping with perceived latency. VOICE_REPLY_INSTRUCTION
      // already forbids work narration too, so off is consistent.
      toolNarration: !willReplyWithVoice,
    })) {
      if (chunk.type === "text") {
        streamedReply += chunk.text;
        stopIndicatorKeepalive();
        refreshIndicator();
        if (!willReplyWithVoice) {
          finalCandidateText += chunk.text;
          const { segments } = finalSegmenter.push(chunk.text);
          for (const segment of segments) {
            await sendTextSegment(segment, "final");
            consumedReplyChars += segment.length;
            finalCandidateSentChars += segment.length;
            if (streaming.bubbleDelayMs > 0) {
              await sleep(streaming.bubbleDelayMs);
            }
          }
        }
      }
      if (chunk.type === "heartbeat") {
        // A heartbeat means the harness IS emitting signal (a streamed
        // thinking delta, or a tool completing) — stop the background
        // keepalive and let the per-chunk refresh drive the indicator.
        stopIndicatorKeepalive();
        refreshIndicator();
        await narration.flush();
      }
      if (chunk.type === "progress") {
        progressCount++;
        // Stash the latest progress note on the active-turn handle so
        // /status can show "currently: <tool>" in real time.
        turnHandle.lastProgressNote = chunk.note.slice(0, 500);
        log.debug("telegram: progress", {
          chatId: msg.conversationId,
          note: chunk.note.slice(0, 200),
        });
        // Only a progress chunk that CARRIES a tool is a tool call (#688).
        // The runner also emits tool-less `progress` for raw non-JSON stdout
        // lines — liveness, like a heartbeat. Treating one as a boundary
        // would split the answer mid-stream and, on voice-out turns,
        // resolveSpokenReply would drop the text before it. Same contract
        // as narrationStreamGate and resume.ts.
        if (chunk.tool) {
          // A tool is about to run. The text emitted since the previous
          // boundary was progress narration unless it already crossed the
          // markdown-aware final-answer splitter and got sent as a readable
          // final bubble. Buffer the unsent remainder for the timed progress
          // flush, then consume it so it is not duplicated in finalText.
          const unsentCandidate = finalCandidateText.slice(
            finalCandidateSentChars,
          );
          if (unsentCandidate.trim().length > 0) {
            narration.append(unsentCandidate);
          }
          consumedReplyChars = streamedReply.length;
          if (toolBoundaries.at(-1) !== streamedReply.length) {
            toolBoundaries.push(streamedReply.length);
          }
          resetFinalCandidate();
          await narration.flush();
        }
        // Re-arm the background keepalive for the tool run. Without this,
        // Multi-minute tool runs cause Telegram's indicator
        // to expire after ~5s, making it look like the bot has frozen.
        // Stopped on the next text/heartbeat/done/error.
        startIndicatorKeepalive();
      }
      if (chunk.type === "replay") {
        // Narration-decay liveness (issue #551): model-written reasoning
        // after a quiet window. A dedicated kind — never a bubble (bubbles
        // persist), never a tool-boundary flush; it refreshes the typing
        // indicator and /status. During long redacted-thinking stretches no
        // chunks flow at all, so the keepalive armed on the last progress
        // chunk keeps the indicator alive through the gap.
        turnHandle.lastProgressNote = chunk.note.slice(0, 500);
        refreshIndicator();
      }
      if (chunk.type === "done") {
        finalReply = chunk.finalText;
        requestedReplyMode = normalizeReplyModeRequest(chunk.meta?.replyMode);
        const meta = chunk.meta as { harnessId?: unknown } | undefined;
        if (typeof meta?.harnessId === "string") {
          chosenHarness = meta.harnessId;
        }
      }
      if (chunk.type === "error") errored = chunk.error;
    }
  } catch (e) {
    errored = (e as Error).message;
    log.error("telegram: turn threw", { error: errored });
  } finally {
    stopIndicatorKeepalive();
    // Cancel the delayed opening-indicator pulse if it hasn't fired yet, so it
    // never emits a tick into an already-finished turn.
    cancelOpeningIndicator();
    // Only deregister if we're still the active turn for this chat.
    // (Defensive: a /reset or /stop could have replaced us.)
    if (activeTurns.get(msg.conversationId) === turnHandle) {
      activeTurns.delete(msg.conversationId);
    }
  }

  // The controller was aborted from outside. Causes:
  //   - "stop"      — /stop slash command (slash handler already replied).
  //   - "reset"     — /reset slash command (handler replied; context window cleared).
  //   - "interrupt" — a new message arrived for this chat; the new
  //                   turn supersedes us. Stay silent so only the new
  //                   reply lands.
  // In every case, suppress the would-be reply.
  if (controller.signal.aborted) {
    const reason = abortReasonString(controller.signal.reason);
    log.info("telegram: turn aborted", {
      chatId: msg.conversationId,
      durationMs: Date.now() - startedAt,
      reason,
    });
    // Persist a synthetic interrupted-pair so the next turn knows what
    // the user just said and that the agent never got to respond.
    // Without this, follow-ups like "actually use blue instead" land
    // with no referent in history and the model is surprised. Skip
    // when:
    //   - reason === "reset"  → /reset just cleared the live context window;
    //                           a turn written now lands above the reset
    //                           watermark and would reappear immediately.
    //   - msg.text.length === 0 → voice message aborted before STT
    //                             completed; nothing meaningful to log.
    await persistInterruptedTurn({
      memory: input.memory,
      persona: input.persona,
      conversation: conversationKey,
      reason,
      userMessage: msg.text,
      partialReply: streamedReply,
      trusted: ctx.principalAuthenticated === true,
      channel: "telegram",
    });
    return;
  }

  // The harness chain failed with a (recoverable) diagnostic — almost
  // always a wedged tool call tripping the idle timeout. We NEVER show the
  // raw internal string: it's English-only and reads like a crash. Instead
  // re-prompt the chain ONCE for a short, language-matched human reply
  // ("hit a snag, mind trying again?") and deliver that like any normal
  // message. If even the recovery turn can't produce text, we stay silent —
  // the diagnostic is already in the journal.
  let recoveryText: string | undefined;
  if (errored) {
    log.error("telegram: turn failed; generating recovery reply", {
      chatId: msg.conversationId,
      error: errored,
    });
    recoveryText = await generateRecoveryReply({
      harnesses,
      userMessage: msg.text,
      personaName: input.persona,
      signal: controller.signal,
    });
  }
  // True only when the turn failed AND recovery couldn't produce anything.
  // `errored` itself is left intact so the telemetry below still records
  // that the underlying turn failed.
  const unrecoverable = !!errored && !recoveryText;

  // The authoritative full reply: a recovery message if we made one, else
  // the harness's done.finalText (possibly reformatted), else whatever
  // streamed live.
  const fullReply = recoveryText ?? finalReply ?? streamedReply;

  // Compute what still needs to be sent after live streaming:
  //   - unrecoverable failure: stay silent (diagnostic is logged, never shown)
  //   - consumed prefix matches: send only the suffix (the part the user
  //     hasn't seen yet, after live final bubbles and classified narration)
  //   - consumed prefix doesn't match (harness reformatted, or a recovery
  //     reply unrelated to the streamed text): send the full reply. We
  //     accept some duplication over silently truncating.
  //   - nothing came back AND nothing visible was sent: "(no reply)"
  //   - nothing came back BUT progress/final bubbles landed: stay silent
  let outText: string;
  if (unrecoverable) {
    outText = "";
  } else if (fullReply.length === 0) {
    // Empty reply: in a DM the "(no reply)" placeholder is a useful signal
    // that the turn produced nothing. In a GROUP it's pure noise — a bot
    // legitimately stays silent for messages aimed at someone else (or when
    // the persona simply chooses not to speak), and rendering "(no reply)"
    // turns that silence into a visible bubble. Suppress it in groups, belt-
    // and-braces with the routing gate that already skips most such turns.
    const isGroupChat =
      msg.chatType === "group" || msg.chatType === "supergroup";
    outText =
      narrationBubblesSent > 0 || finalBubblesSent > 0 || isGroupChat
        ? ""
        : "(no reply)";
  } else {
    outText = resolveOutgoingSuffix(
      fullReply,
      streamedReply,
      consumedReplyChars,
    );
  }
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

  // Re-read reply-mode state after the harness finishes, so a model/tool call
  // to `phantombot reply-mode text|voice|disable` can affect this final reply
  // without every harness having to emit meta.replyMode. Do not switch into
  // voice after text/progress bubbles have already been sent; that would mix
  // wire formats for one answer and duplicate streamed content.
  modalityOverride = await getReplyModeOverride({
    persona: input.persona,
    conversation: conversationKey,
    ttlMs: DEFAULT_REPLY_MODE_OVERRIDE_TTL_MS,
  });
  willReplyWithVoice = resolveWillReplyWithVoice(modalityOverride);
  if (willReplyWithVoice && (narrationBubblesSent > 0 || finalBubblesSent > 0)) {
    willReplyWithVoice = false;
  }

  // Voice in → voice out (when TTS is configured AND we have something to
  // say — including a recovery reply). Text in → text out, always. The
  // reply lands as a fresh message, so Telegram pushes a notification —
  // important when the user kicked off a long job and walked away.
  //
  // Voice-out speaks only the answer — the text after the last tool, not the
  // pre-tool narration the model wrote anyway (resolveSpokenReply) — as ONE
  // voice note (voiceNoteSegments splits only past the TTS request limit).
  // Text streaming is disabled for voice, so nothing was
  // sent before this point.
  let sentAsVoice = false;
  try {
    if (willReplyWithVoice && !unrecoverable && fullReply.length > 0) {
      // A card is never spoken (nor sent by the text fallback below).
      const spokenReply = stripOpenUiCards(
        recoveryText ??
        resolveSpokenReply(fullReply, streamedReply, toolBoundaries),
      );
      for (const segment of voiceNoteSegments(spokenReply)) {
        const r = await synthesize(input.config, segment);
        if (r.ok) {
          await input.transport.sendVoice(
            msg.conversationId,
            r.audio.data,
            r.audio.mime,
          );
          sentAsVoice = true;
        } else {
          log.warn("telegram: TTS failed; falling back to text", {
            error: r.error,
          });
          await sendFinalSegments(spokenReply);
          sentAsVoice = false;
          break;
        }
      }
    } else if (outText.length > 0) {
      // Empty outText is intentional silence: streaming/progress bubbles
      // already delivered all useful output, or the turn failed
      // unrecoverably (diagnostic logged, nothing shown). Otherwise, split
      // the remaining final reply — a normal answer or a recovery message —
      // into markdown-safe Telegram bubbles.
      await sendFinalSegments(outText);
    }
  } catch (e) {
    log.error("telegram: send failed", {
      error: (e as Error).message,
      chatId: msg.conversationId,
    });
  }

  log.info("telegram: complete", {
    chatId: msg.conversationId,
    durationMs: Date.now() - startedAt,
    replyChars: outText.length,
    consumedReplyChars,
    narrationBubbles: narrationBubblesSent,
    finalBubbles: finalBubblesSent,
    progressEvents: progressCount,
    harness: chosenHarness ?? (errored ? "(error)" : "(unknown)"),
    modality: sentAsVoice ? "voice" : "text",
    inputModality: isVoice ? "voice" : "text",
    modalityOverride: modalityOverride ?? "none",
    ok: !errored,
    // Turn failed at the harness level but a language-matched recovery
    // reply was generated and delivered instead of a raw diagnostic.
    recovered: !!errored && !unrecoverable,
  });
}
