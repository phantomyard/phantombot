/**
 * Shared streaming helpers for the chat channels.
 *
 * Both the Telegram engine (`src/channels/core/engine.ts`) and the PhantomChat
 * server (`src/channels/phantomchat/server.ts`) run the same progressive-bubble
 * state machine: a markdown-aware splitter turns streamed `text` chunks into
 * bubbles, tool boundaries reclassify the un-sent remainder as progress
 * narration, and a post-loop step reconciles the streamed prefix against the
 * harness's authoritative final answer.
 *
 * This module extracts the pieces of that machine that were byte-identical (or
 * trivially different) between the two loops so there is a single source of
 * truth. It intentionally does NOT try to unify the whole loop — the two
 * channels diverge in transport addressing (Telegram's opaque `conversationId`
 * vs PhantomChat's `senderHex`/`groupId` + group routing) and in Telegram's
 * extra failure-handling (recovery, abort persistence, `(no reply)`). That
 * larger unification is deliberately out of scope; see issue #245 (Tier B).
 */

import type { TelegramStreamingSettings } from "../../config.ts";
import { splitIntoSegments, type StreamSegmenterOptions } from "../streamSegmenter.ts";
import { matchAtMentions } from "./routing.ts";

/**
 * Build the markdown-aware splitter options from the streaming config. Used for
 * both the live `StreamSegmenter` and the post-loop `splitIntoSegments` calls,
 * so the same bubble sizing applies to streamed and trailing text alike.
 */
export function segmenterOptionsFor(
  streaming: TelegramStreamingSettings,
): StreamSegmenterOptions {
  return {
    maxSentences: streaming.bubbleMaxSentences,
    maxChars: streaming.bubbleMaxChars,
  };
}

/**
 * Reconcile the authoritative full reply against what already streamed live.
 *
 *   - consumed prefix matches: return only the suffix the user hasn't seen yet
 *     (the part after live final bubbles and classified narration).
 *   - consumed prefix doesn't match (harness reformatted the answer, or a
 *     recovery reply unrelated to the streamed text): return the full reply. We
 *     accept some duplication over silently truncating.
 *
 * Callers handle the empty / unrecoverable / `(no reply)` cases around this;
 * this helper is only the "suffix vs full" decision, which was byte-identical
 * across the two channels.
 */
export function resolveOutgoingSuffix(
  fullReply: string,
  streamedReply: string,
  consumedReplyChars: number,
): string {
  if (
    consumedReplyChars > 0 &&
    fullReply.startsWith(streamedReply.slice(0, consumedReplyChars))
  ) {
    return fullReply.slice(consumedReplyChars);
  }
  return fullReply;
}

/**
 * What a voice-out turn should SPEAK.
 *
 * Voice-out turns stream no text, so every pre-tool line ("checking your
 * calendar…") is still sitting in the reply when the turn ends. Pre-tool
 * narration is switched off in the prompt for voice turns (`toolNarration:
 * false`), but models narrate anyway, and synthesizing the whole reply read
 * every one of those lines aloud. Speak only the answer instead:
 *
 *   - no tool ran: the whole reply.
 *   - text after the last tool: that text (the answer).
 *   - nothing after the last tool (the model answered, THEN ran a last tool
 *     such as a memory capture): the last stretch between tools that said
 *     something — the answer, not the opening narration.
 *   - the authoritative reply no longer starts with what streamed (the harness
 *     reformatted it): the whole reply. Duplication beats silence.
 *
 * `toolBoundaries` are `streamedReply.length` at each TOOL-BACKED `progress`
 * chunk (one carrying `tool`; tool-less progress is liveness, #688), in
 * order. Recovery replies are not routed through here: they replace the
 * streamed text entirely and are spoken whole.
 */
export function resolveSpokenReply(
  fullReply: string,
  streamedReply: string,
  toolBoundaries: readonly number[],
): string {
  if (toolBoundaries.length === 0) return fullReply;
  const last = toolBoundaries[toolBoundaries.length - 1]!;
  if (last <= 0 || !fullReply.startsWith(streamedReply.slice(0, last))) {
    return fullReply;
  }
  const after = fullReply.slice(last);
  if (after.trim().length > 0) return after;
  for (let i = toolBoundaries.length - 1; i >= 0; i--) {
    const start = i === 0 ? 0 : toolBoundaries[i - 1]!;
    const stretch = streamedReply.slice(start, toolBoundaries[i]!);
    if (stretch.trim().length > 0) return stretch;
  }
  return fullReply;
}

export interface NarrationControllerOptions {
  /** Streaming config; only `narrationFlushMs` (the flush cadence) is read. */
  streaming: TelegramStreamingSettings;
  /**
   * Whether interim narration bubbles are wanted for this conversation (the
   * `/chattiness` gate). When false, buffered narration is silently dropped —
   * the final reply path is unaffected.
   */
  enabled: boolean;
  /** Publish one coalesced narration bubble (channel-specific transport). */
  send: (text: string) => Promise<void>;
  /**
   * Optional extra suppression, evaluated live on each flush. Telegram uses
   * this for `willReplyWithVoice` (voice-out synthesizes once at the end, so
   * interim narration would just lengthen the spoken output). PhantomChat
   * passes nothing.
   */
  suppress?: () => boolean;
  /**
   * NOTE(#580): the language gate used to live HERE, on the narration buffer.
   * It moved up to the orchestrator's chunk stream (lib/narrationStreamGate.ts)
   * so ACP, the TUI and `ask` — which have no narration classifier of their
   * own — are covered by the same implementation. By the time narration
   * reaches this controller it has already been gated; do not re-add a copy.
   */
}

/**
 * Coalesce progress narration and flush it on a clock rather than on every tool
 * boundary. Tool boundaries `append()` the preceding un-sent text as narration;
 * `flush()` decides when — if ever — that buffered text becomes a bubble,
 * throttled to at most one bubble per `narrationFlushMs`.
 *
 * Owns its buffer + last-flush clock internally so both channels share one
 * implementation. The final-answer splitter state stays in the caller because
 * its per-segment send is interleaved with channel-specific transport calls.
 */
export interface NarrationController {
  /** Add classified narration text to the pending buffer. */
  append(text: string): void;
  /**
   * Emit the buffered narration as a single bubble if the throttle window has
   * elapsed (or `force` is set) and narration is enabled + not suppressed.
   */
  flush(force?: boolean): Promise<void>;
}

export function createNarrationController(
  opts: NarrationControllerOptions,
): NarrationController {
  let buffer = "";
  let lastFlushAt = Date.now();

  return {
    append(text: string): void {
      buffer += text;
    },
    async flush(force = false): Promise<void> {
      if (opts.suppress?.()) return;
      if (!opts.enabled) return;
      if (buffer.trim().length === 0) return;
      const now = Date.now();
      if (!force && now - lastFlushAt < opts.streaming.narrationFlushMs) {
        return;
      }
      const pending = buffer;
      buffer = "";
      lastFlushAt = now;
      // Everything in the buffer was withheld — there is nothing to publish,
      // and an empty bubble is worse than no bubble.
      if (pending.trim().length === 0) return;
      await opts.send(pending);
    },
  };
}

/**
 * Longest text synthesized as ONE voice note. A voice-out reply is one note,
 * not a run of clips: the person asked a question and gets one answer back.
 * Only a reply over this is split, at sentence boundaries, purely to stay
 * under the TTS providers' per-request limit (OpenAI-compatible: 4096 chars).
 */
export const VOICE_NOTE_MAX_CHARS = 4_000;
/** Target size of each part of an over-long reply. The splitter cuts at the
 *  first sentence boundary PAST its target, so aim well under the limit. */
const VOICE_NOTE_SPLIT_CHARS = 3_000;

/** The voice notes to synthesize for `spoken`: one, unless it is too long. */
export function voiceNoteSegments(spoken: string): string[] {
  const text = spoken.trim();
  if (text.length === 0) return [];
  if (text.length <= VOICE_NOTE_MAX_CHARS) return [text];
  return splitIntoSegments(text, {
    maxSentences: Number.MAX_SAFE_INTEGER,
    maxChars: VOICE_NOTE_SPLIT_CHARS,
  }).flatMap(hardCutVoiceNote);
}

/** The sentence splitter only cuts at sentence boundaries, so a run with none
 *  (one long sentence, a pasted blob) comes back over the TTS limit. Cut such
 *  a part at the last whitespace before the limit — or at the limit itself
 *  when there is none — so no request ever exceeds `VOICE_NOTE_MAX_CHARS`. */
function hardCutVoiceNote(part: string): string[] {
  const out: string[] = [];
  let rest = part.trim();
  while (rest.length > VOICE_NOTE_MAX_CHARS) {
    const window = rest.slice(0, VOICE_NOTE_MAX_CHARS + 1);
    const ws = window.search(/\s\S*$/);
    const cut = ws > 0 ? ws : VOICE_NOTE_MAX_CHARS;
    out.push(rest.slice(0, cut).trim());
    rest = rest.slice(cut).trim();
  }
  if (rest.length > 0) out.push(rest);
  return out;
}

/**
 * Split a voice-out reply into what is SPOKEN to the person who asked and the
 * handoff that must go out as TEXT.
 *
 * An @mention only wakes a teammate when it is in a text message: inside a
 * voice note it is audio, nobody reads it, and the handoff silently never
 * lands. So the first paragraph that @mentions anyone in `names` (everyone in
 * the group except the person being answered) starts the handoff, and it runs
 * to the end of the reply — a handoff goes out whole, with the checklist or
 * detail that follows the mention. Everything before it is spoken.
 *
 * Paragraphs are blank-line separated, never cut inside a code fence. With no
 * such mention the whole reply is spoken and `handoff` is empty.
 */
export function splitSpokenHandoff(
  reply: string,
  names: readonly string[],
): { spoken: string; handoff: string } {
  const live = names.filter((n) => n.trim().length > 0);
  if (live.length === 0) return { spoken: reply, handoff: "" };
  // Start offsets of each paragraph, skipping blank lines inside fences.
  const starts: number[] = [0];
  let fence: string | undefined;
  let offset = 0;
  let blankRun = false;
  for (const line of reply.split("\n")) {
    const marker = /^\s*(```|~~~)/.exec(line)?.[1];
    if (marker && (fence === undefined || fence === marker)) {
      fence = fence === undefined ? marker : undefined;
    }
    if (fence === undefined && line.trim().length === 0) {
      blankRun = true;
    } else if (blankRun) {
      starts.push(offset);
      blankRun = false;
    }
    offset += line.length + 1;
  }
  for (let i = 0; i < starts.length; i++) {
    const block = reply.slice(starts[i]!, starts[i + 1] ?? reply.length);
    if (matchAtMentions(block, [...live]).length > 0) {
      return {
        spoken: reply.slice(0, starts[i]!).trim(),
        handoff: reply.slice(starts[i]!).trim(),
      };
    }
  }
  return { spoken: reply, handoff: "" };
}
