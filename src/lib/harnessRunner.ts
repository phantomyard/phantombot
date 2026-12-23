/**
 * Shared kill/timeout coordination for harness subprocesses.
 *
 * Every harness needs the same machinery:
 *
 *   - spawn the binary in a fresh process group (so grandchildren die too)
 *   - run an idle timer that resets on useful activity from stdout
 *   - optionally run a hard wall-clock timer that never resets
 *   - listen for an external AbortSignal (the user typed /stop)
 *   - on any of those firing, SIGTERM → 5s grace → SIGKILL the whole group
 *
 * Factoring this into one place keeps the three harness files focused on
 * their per-CLI parsing and prevents the kill semantics from drifting.
 *
 * Usage shape:
 *
 *   const runner = createKillCoordinator({
 *     proc, idleTimeoutMs, hardTimeoutMs, signal, harnessId,
 *   });
 *   try {
 *     for await (const chunk of proc.stdout) {
 *       runner.touch("productive"); // resets idle timer
 *       // ...emit chunks...
 *     }
 *   } finally {
 *     await runner.dispose();
 *   }
 *   const cause = runner.killCause();   // 'timeout' | 'idle' | 'aborted' | undefined
 */

import type { FileSink, Subprocess, SpawnOptions } from "bun";
import { killProcessGroup } from "./processGroup.ts";
import { log } from "./logger.ts";
import {
  classifyFailure,
  parseRetryAfterMs,
  parseRetryDeadlineMs,
} from "./harnessAlert.ts";
import { redactForLog } from "./redact.ts";
import type { HarnessChunk, HarnessRequest } from "../harnesses/types.ts";
import {
  isReasoningCapture,
  ReasoningReplay,
  type ParseEventResult,
  type ReasoningReplayConfig,
  replayChunk,
} from "../harnesses/reasoningReplay.ts";

type HarnessSubprocess = Subprocess<
  SpawnOptions.Writable,
  SpawnOptions.Readable,
  SpawnOptions.Readable
>;

export type KillCause =
  | "timeout"
  | "idle"
  | "tool"
  | "startup"
  | "aborted"
  | "policy"
  | "abandoned"
  | "soft"
  | undefined;
export type HarnessActivity = "model" | "tool" | "productive";
export type ToolBoundary = { phase: "start" | "end"; id: string };

export interface KillCoordinatorOpts {
  proc: HarnessSubprocess;
  /** Kill if no chunk seen for this long. Resets via touch(). */
  idleTimeoutMs: number;
  /** Hard wall-clock cap. Never resets. Omit to disable the wall-clock SIGTERM. */
  hardTimeoutMs?: number;
  /**
   * Soft wall-clock deadline (issue #639). Fires BEFORE hardTimeoutMs and
   * kills with cause "soft" — the same SIGTERM-to-process-group interrupt a
   * channel interrupt uses, but orchestrator-initiated: the turn gets a
   * wrap-up nudge instead of dying at the cap. Omit to disable (the
   * backstop is then hardTimeoutMs alone).
   */
  softTimeoutMs?: number;
  /**
   * Cap on time-to-FIRST-stdout-byte. Distinct from idleTimeoutMs, which only
   * starts biting once output has begun and then resets on every chunk — a
   * subprocess that emits NOTHING at all still had to wait the full idle window
   * (default 300s) before the idle timer fired. This bounds that startup phase
   * separately so a harness wedged BEFORE it produces any output (the classic
   * case: `claude --print` blocking its MCP `initialize` handshake on a proxy
   * that never answers — e.g. under Windows SQLite lock contention) fails over
   * to the next harness in seconds, not minutes. Cleared on the first stdout
   * byte via firstOutput(); after that, only idle/hard/tool timers apply. Omit
   * to disable (legacy behaviour: only the idle window bounds startup silence).
   */
  startupTimeoutMs?: number;
  /**
   * Wall-clock cap on how long a SINGLE contiguous tool-run may keep resetting
   * the idle timer via `"tool"` activity WITHOUT any productive output.
   * Measured from the start of the tool-run; any productive output resets the
   * budget. Past this cap, tool activity stops deferring the idle kill, so a
   * wedged-but-chattery tool trips the idle timeout instead of surviving to the
   * hard cap. Omit to disable (tool activity resets the idle timer for as long
   * as it keeps arriving — the legacy behaviour). See touch() and issue #351.
   */
  toolTimeoutMs?: number;
  /**
   * Cap on how long PAYLOAD-LESS MODEL activity alone (bare heartbeats,
   * nameless `toolcall_*` noise) may keep deferring the idle kill, measured
   * from the last PRODUCTIVE output (text, tool start/result, done, and —
   * since 2026-11-03 — a non-empty reasoning delta). Model activity extends
   * the idle deadline to at most `lastProductiveAt + thinkingTimeoutMs`; it can
   * never shorten a deadline already armed. The idle window is a FLOOR, not
   * something this budget overrides: a heartbeat-only stream dies at
   * `lastProductiveAt + max(idleTimeoutMs, thinkingTimeoutMs)`, so a budget
   * below the idle timeout simply means "heartbeats buy nothing extra".
   *
   * Defaults to `DEFAULT_THINKING_TIMEOUT_MS` (10 min) in runHarnessProcess,
   * because a liveness-only stream that is never killed is exactly the
   * 2026-09-16 hang (40 min on "Thinking...") and issue #641 (873s of nameless
   * `toolcall_*` noise). Genuine long reasoning is unaffected: a non-empty
   * reasoning delta is classified `"productive"` by every adapter and re-arms
   * the full idle window on its own.
   */
  thinkingTimeoutMs?: number;
  /** External abort, e.g. user typed /stop. */
  signal?: AbortSignal;
  /** For log lines only. */
  harnessId: string;
  /** Grace period between SIGTERM and SIGKILL. Default 5000ms. */
  graceMs?: number;
}

export interface KillCoordinator {
  /**
   * Record subprocess activity.
   *
   * - productive: visible text, completed tool output, non-JSON stdout, done
   * - model: model-side thinking/progress while no tool is known to be running
   * - tool: tool invocation/start; later generic model heartbeats do not extend
   *   the idle window until productive output arrives
   */
  touch(activity?: HarnessActivity): void;
  /**
   * Signal that the subprocess has produced its first stdout byte, cancelling
   * the startup timer (see startupTimeoutMs). Idempotent and cheap — the runner
   * calls it on every stdout chunk; only the first call does anything. A no-op
   * when startupTimeoutMs was not set or the coordinator already fired/disposed.
   */
  firstOutput(): void;
  toolStart(id: string): void;
  toolEnd(id: string): void;
  hasInFlightTools(): boolean;
  toolWasInFlightAtKill(): boolean;
  /** Stop all timers and detach signal listener. Idempotent. */
  dispose(): Promise<void>;
  /**
   * Kill the process group immediately as a POLICY violation (terminal
   * tripwire fired). Same SIGTERM → grace → SIGKILL path as the timers;
   * idempotent and a no-op once a cause is set or the coordinator is
   * disposed.
   */
  terminate(): void;
  /**
   * Kill the process group because the CONSUMER stopped reading (the
   * orchestrator failed over on a recoverable, non-terminal error chunk, or
   * the caller broke out of the stream). A harness we are no longer listening
   * to must not keep running: it would carry on executing tool calls in
   * parallel with the fallback harness answering the same prompt.
   *
   * SIGKILLs the group with NO grace (nobody reads its output any more, so
   * there is nothing to shut down gracefully for) and RESOLVES only once the
   * process has exited. The caller must await it before the stream closes:
   * a fire-and-forget kill let a SIGTERM-ignoring primary keep running tools
   * for the whole grace window while the fallback started (review of #572).
   * If a kill is already under way for another cause, awaits that one.
   * Resolves immediately if the process already exited or was disposed.
   */
  abandon(): Promise<void>;
  /** Why the process was killed, if it was. undefined = exited normally. */
  killCause(): KillCause;
}

export function createKillCoordinator(
  opts: KillCoordinatorOpts,
): KillCoordinator {
  const graceMs = opts.graceMs ?? 5000;
  let cause: KillCause;
  let disposed = false;
  const inFlightTools = new Map<
    string,
    ReturnType<typeof setTimeout> | undefined
  >();
  let toolInFlightAtKill = false;
  let killDone: Promise<void> | undefined;

  const triggerKill = (
    newCause: Exclude<KillCause, undefined>,
    killGraceMs: number = graceMs,
  ): void => {
    if (cause || disposed) return;
    toolInFlightAtKill = inFlightTools.size > 0;
    cause = newCause;
    log.warn(`${opts.harnessId}.invoke killed: ${newCause}`, {
      idleTimeoutMs: opts.idleTimeoutMs,
      hardTimeoutMs: opts.hardTimeoutMs ?? "disabled",
    });
    // Fire-and-forget for timers and aborts; the for-await over stdout will
    // end naturally as the kernel closes the pipe after SIGKILL. abandon()
    // awaits the same promise instead.
    killDone = killProcessGroup(opts.proc, killGraceMs).catch(() => {});
  };

  let idleTimer: ReturnType<typeof setTimeout> | undefined;
  let idleDeadline = 0;
  // Last PRODUCTIVE output (or spawn). Model-only activity cannot push the
  // idle deadline past lastProductiveAt + thinkingTimeoutMs.
  let lastProductiveAt = Date.now();
  const armIdleAt = (deadline: number): void => {
    if (idleTimer) clearTimeout(idleTimer);
    idleDeadline = deadline;
    idleTimer = setTimeout(
      () => triggerKill("idle"),
      Math.max(0, deadline - Date.now()),
    );
  };
  const armIdle = (): void => armIdleAt(Date.now() + opts.idleTimeoutMs);
  armIdle();
  const hardTimer: ReturnType<typeof setTimeout> | undefined =
    opts.hardTimeoutMs === undefined
      ? undefined
      : setTimeout(() => triggerKill("timeout"), opts.hardTimeoutMs);
  // Soft deadline (#639): fires BEFORE the hard cap. Same interrupt path,
  // distinct cause, so the orchestrator can nudge instead of failing over.
  const softTimer: ReturnType<typeof setTimeout> | undefined =
    opts.softTimeoutMs === undefined
      ? undefined
      : setTimeout(() => triggerKill("soft"), opts.softTimeoutMs);
  // Startup timer: fires only if the subprocess emits NO stdout at all before
  // it elapses. Cancelled by firstOutput() on the first stdout byte. See
  // KillCoordinatorOpts.startupTimeoutMs.
  let startupTimer: ReturnType<typeof setTimeout> | undefined =
    opts.startupTimeoutMs === undefined
      ? undefined
      : setTimeout(() => triggerKill("startup"), opts.startupTimeoutMs);

  const onAbort = (): void => triggerKill("aborted");
  if (opts.signal) {
    if (opts.signal.aborted) {
      onAbort();
    } else {
      opts.signal.addEventListener("abort", onAbort, { once: true });
    }
  }

  return {
    touch(activity: HarnessActivity = "productive"): void {
      if (cause || disposed) return;
      if (inFlightTools.size > 0) return;
      if (activity === "model" && opts.thinkingTimeoutMs !== undefined) {
        // Heartbeats prove the process is alive, not that it is getting
        // anywhere. Extend the idle deadline only within the thinking budget,
        // and never pull an already-armed deadline earlier.
        const now = Date.now();
        const target = Math.min(
          now + opts.idleTimeoutMs,
          lastProductiveAt + opts.thinkingTimeoutMs,
        );
        if (target > idleDeadline) armIdleAt(target);
        return;
      }
      lastProductiveAt = Date.now();
      armIdle();
    },
    firstOutput(): void {
      if (cause || disposed) return;
      if (startupTimer) {
        clearTimeout(startupTimer);
        startupTimer = undefined;
      }
    },
    toolStart(id: string): void {
      if (cause || disposed || inFlightTools.has(id)) return;
      if (idleTimer) clearTimeout(idleTimer);
      idleTimer = undefined;
      const timeoutMs = opts.toolTimeoutMs ?? opts.hardTimeoutMs;
      const timer = timeoutMs !== undefined && Number.isFinite(timeoutMs)
        ? setTimeout(() => triggerKill("tool"), Math.max(0, timeoutMs))
        : undefined;
      inFlightTools.set(id, timer);
    },
    toolEnd(id: string): void {
      if (disposed) return;
      const timer = inFlightTools.get(id);
      if (!inFlightTools.has(id)) return;
      if (timer) clearTimeout(timer);
      inFlightTools.delete(id);
      if (!cause && inFlightTools.size === 0) {
        // A finished tool is productive output: it restarts the thinking budget.
        lastProductiveAt = Date.now();
        armIdle();
      }
    },
    hasInFlightTools(): boolean {
      return inFlightTools.size > 0;
    },
    toolWasInFlightAtKill(): boolean {
      return toolInFlightAtKill;
    },
    terminate(): void {
      triggerKill("policy");
    },
    async abandon(): Promise<void> {
      if (cause) return killDone;
      if (disposed) return;
      const exitCode = (opts.proc as { exitCode?: number | null }).exitCode;
      if (exitCode !== null && exitCode !== undefined) return;
      triggerKill("abandoned", 0);
      await killDone;
    },
    async dispose(): Promise<void> {
      if (disposed) return;
      disposed = true;
      if (idleTimer) clearTimeout(idleTimer);
      for (const timer of inFlightTools.values()) {
        if (timer) clearTimeout(timer);
      }
      inFlightTools.clear();
      if (hardTimer) clearTimeout(hardTimer);
      if (softTimer) clearTimeout(softTimer);
      if (startupTimer) clearTimeout(startupTimer);
      if (opts.signal && !opts.signal.aborted) {
        opts.signal.removeEventListener("abort", onAbort);
      }
    },
    killCause(): KillCause {
      return cause;
    },
  };
}

/*
 * Suffix marking the hard wall-clock cap error message, and the matcher for
 * it. Exported so callers that act on error chunks (e.g. the pi coder-swap
 * retry ladder) can recognise "the FINAL timer killed this run" without
 * re-hardcoding the string in two places.
 */
export const HARD_CAP_ERROR_SUFFIX = "(hard wall-clock cap)";

/** Suffix marking the soft-deadline kill message (issue #639). Exported so
 *  the orchestrator can recognise a nudge-requesting interrupt without
 *  re-hardcoding the string; mirrors HARD_CAP_ERROR_SUFFIX. */
export const SOFT_CAP_ERROR_SUFFIX = "(soft deadline)";

export function isHardCapError(error: string): boolean {
  return error.endsWith(HARD_CAP_ERROR_SUFFIX);
}

/**
 * Render the standard "killed by X" HarnessChunk for a kill cause.
 * Returns undefined if the process exited naturally (no kill).
 *
 *   - "timeout"  → recoverable (orchestrator advances to next harness)
 *   - "idle"     → recoverable (same — wedged subprocess, try a different one)
 *   - "startup"  → recoverable (never produced output — likely wedged on init;
 *     orchestrator falls through fast instead of eating the full idle window)
 *   - "aborted"  → non-recoverable (user said /stop and meant it)
 *   - "policy"   → recoverable (terminal tripwire; normally unreachable here
 *     because the tripwire's own error chunk was already yielded and the
 *     generator returned — this is the belt-and-suspenders fallback)
 *
 * The cause is also carried STRUCTURALLY on the chunk as `killCause`, because
 * the orchestrator branches on it: an `idle` kill that had already produced
 * output gets a resume-with-context respawn (issue #459). Keep the two in sync
 * — the string is for humans, the field is for code.
 */
export function killCauseToErrorChunk(
  cause: KillCause,
  harnessId: string,
  hardTimeoutMs: number | undefined,
  idleTimeoutMs: number,
  startupTimeoutMs?: number,
  toolInFlightAtKill = false,
  softTimeoutMs?: number,
):
  | {
      type: "error";
      error: string;
      recoverable: boolean;
      killCause?: Exclude<KillCause, undefined>;
      toolInFlightAtKill?: true;
    }
  | undefined {
  if (cause === "timeout") {
    return {
      type: "error",
      error: `${harnessId} timed out after ${hardTimeoutMs ?? "unknown"}ms ${HARD_CAP_ERROR_SUFFIX}`,
      recoverable: true,
      killCause: cause,
    };
  }
  if (cause === "idle") {
    return {
      type: "error",
      error: `${harnessId} timed out after ${idleTimeoutMs}ms with no output (likely wedged on a tool call)`,
      recoverable: !toolInFlightAtKill,
      killCause: cause,
      toolInFlightAtKill: toolInFlightAtKill ? true : undefined,
    };
  }
  if (cause === "tool") {
    return {
      type: "error",
      error: `${harnessId}:tool_timeout`,
      recoverable: false,
      killCause: cause,
    };
  }
  if (cause === "startup") {
    return {
      type: "error",
      error: `${harnessId} produced no output within ${startupTimeoutMs ?? "unknown"}ms of startup (likely wedged on the MCP/init handshake)`,
      recoverable: true,
      killCause: cause,
    };
  }
  if (cause === "aborted") {
    return {
      type: "error",
      error: "stopped",
      recoverable: false,
      killCause: cause,
    };
  }
  if (cause === "policy") {
    return {
      type: "error",
      error: `${harnessId} killed by policy tripwire`,
      recoverable: true,
      killCause: cause,
    };
  }
  if (cause === "soft") {
    return {
      type: "error",
      error: `${harnessId} soft deadline after ${softTimeoutMs ?? "unknown"}ms ${SOFT_CAP_ERROR_SUFFIX}`,
      recoverable: false,
      killCause: cause,
    };
  }
  if (cause === "abandoned") {
    // Normally unreachable: abandon() only fires once the consumer has
    // stopped reading, so nobody sees this chunk. Kept for exhaustiveness.
    return {
      type: "error",
      error: `${harnessId} abandoned by the orchestrator`,
      recoverable: true,
      killCause: cause,
    };
  }
  return undefined;
}

/**
 * Drain a subprocess stderr stream line-by-line, invoking `onLine` for every
 * non-empty trimmed line. Swallows read errors (a stderr drain must never take
 * down the harness). This is the single copy of the buffer/decode/split loop
 * that used to be duplicated verbatim in every harness file; per-harness
 * policy (log level, banner filtering, HTTP-status scanning) lives in `onLine`.
 */
export async function drainStderr(
  stream: ReadableStream<Uint8Array>,
  onLine: (line: string) => void,
  maxPendingBytes = 1_000_000,
): Promise<void> {
  const decoder = new TextDecoder();
  let buf = "";
  // Set while swallowing the remainder of an oversized unterminated line.
  // We never emit fragments of it: a slice boundary can split credential-
  // shaped content (e.g. `API_KEY=` exactly at the cap) so each half evades
  // the redactor downstream — the label line and a naked value (PR #464).
  let discardingOversized = false;
  const emit = (line: string): void => {
    const trimmed = line.trim();
    if (trimmed) onLine(trimmed);
  };
  try {
    for await (const chunk of stream) {
      buf += decoder.decode(chunk, { stream: true });
      if (discardingOversized) {
        // Still inside the oversized line — swallow until its newline.
        const nl = buf.indexOf("\n");
        if (nl === -1) {
          buf = "";
          continue;
        }
        buf = buf.slice(nl + 1);
        discardingOversized = false;
      }
      // Emit complete lines first, then judge the trailing unterminated
      // partial against the cap. That way a line is either emitted whole
      // (the redactor sees its full context) or replaced by the marker —
      // never sliced at the cap boundary.
      const lines = buf.split("\n");
      buf = lines.pop() ?? "";
      for (const line of lines) emit(line);
      if (buf.length >= maxPendingBytes) {
        // Pathological: an unterminated line larger than the pending cap.
        // Replace it with a content-free truncation marker and drop its
        // remainder as it streams in — memory stays bounded and no fragment
        // of the line is ever emitted independently (which could split a
        // credential across the cap boundary, PR #464).
        emit(`[stderr line truncated: exceeded ${maxPendingBytes} bytes]`);
        buf = "";
        discardingOversized = true;
      }
    }
    // Flush the final unterminated line — stderr often isn't newline-terminated
    // (e.g. `printf fatal >&2; exit 1`), and dropping it would lose the exact
    // failure line we're trying to surface. If we were mid-discard of an
    // oversized line, the tail is that line's overflow — it was already
    // replaced by the truncation marker, so it must not be emitted.
    if (!discardingOversized) emit(buf);
    emit(decoder.decode());
  } catch {
    /* swallow — stderr drain shouldn't take down the harness */
  }
}

/**
 * The shared "run the subprocess and pump its JSONL stdout" engine.
 *
 * Every harness used to reimplement this same body: write stdin, arm the kill
 * coordinator, drain stderr, loop over stdout splitting on newlines, JSON.parse
 * each line, translate it to a HarnessChunk via the harness's parser, feed the
 * idle timer via the harness's activity classifier, accumulate `text` chunks
 * into finalText, capture a mid-stream `done` event's meta, then after the loop
 * translate kill-cause / exit-code into the terminal chunk. ~70% of each
 * harness file was this. Now it lives here once; harnesses supply only the
 * per-CLI variable points via the spec.
 *
 * The caller spawns the process (it owns the CLI-specific args/env/stdin-mode)
 * and hands the live Subprocess in. The generator yields the same chunk stream
 * the old hand-written loops did — `done`/`error` are always synthesized HERE,
 * so a parser that returns a `done` chunk mid-stream only contributes its meta.
 */
export interface HarnessProcessSpec {
  /** The already-spawned subprocess. The harness owns args/env/stdin-mode. */
  proc: HarnessSubprocess;
  /** The originating request (for timeouts, signal, harnessId labelling). */
  req: HarnessRequest;
  /** Stable harness id, e.g. "claude". Used in logs and terminal chunks. */
  harnessId: string;
  /** Payload to write to stdin then close. Omit for argv-only harnesses (pi). */
  stdinPayload?: string;
  /**
   * Translate one parsed stdout line into a HarnessChunk — or, when the line
   * carries model reasoning the harness wants captured for the narration-decay
   * replay (issue #551), a ReasoningCapture: the reasoning text goes into the
   * replay buffer and `chunk` (usually a payload-less heartbeat) continues
   * downstream exactly as if the parser had returned it directly.
   */
  parseEvent: (parsed: unknown) => ParseEventResult;
  /** Identify parser-native tool lifecycle events without changing chunks. */
  toolBoundary?: (parsed: unknown) =>
    | ToolBoundary
    | ToolBoundary[]
    | undefined;
  /**
   * Narration-decay replay config (issue #551). When present, the engine
   * buffers model reasoning the parser captures and, after a quiet window
   * with no narration/text/progress, emits the newest un-emitted reasoning
   * (or a fresh narration/tool-note fallback) as a payload-less `progress`
   * row. Omit to disable (degraded/background callers are unaffected).
   */
  reasoningReplay?: Partial<ReasoningReplayConfig>;
  /** Classify a chunk for the idle timer (model / tool / productive). */
  activity: (parsed: unknown, chunk: HarnessChunk) => HarnessActivity;
  /**
   * Build the terminal `done` chunk's meta from the accumulated final text and
   * the meta captured from any mid-stream `done` event the parser emitted
   * (codex usage, provider stats). Always includes whatever the harness wants —
   * harnessId is the caller's responsibility to add.
   */
  buildDoneMeta: (
    finalText: string,
    captured: Record<string, unknown> | undefined,
  ) => Record<string, unknown>;
  /** Cap for a non-JSON progress note. Omit for the full line (claude/pi). */
  progressNoteLimit?: number;
   /** Side-effect for each non-JSON stdout line (e.g. provider debug log). */
  onNonJsonLine?: (line: string) => void;
  /** Per-line stderr handler. Defaults to a debug log tagged with harnessId. */
  onStderrLine?: (line: string) => void;
   /** Parse the decoder tail after stdout closes, when an adapter needs it. */
  flushTail?: boolean;
  /**
   * Require an explicit completion signal before treating an exit-0 run as a
   * finished answer. When true, the engine yields the terminal `done` on exit 0
   * ONLY if the parser emitted at least one `done` chunk during the stream (the
   * harness's "the model finished" marker); otherwise it yields a recoverable
   * error so the orchestrator falls through to the next harness.
   *
   * This exists for harnesses whose stream carries no native terminal `done`
   * and would otherwise derive completion from the exit code alone — pi, whose
   * only completion signal is `turn_end` (issue #352). A run that exits 0
   * mid-task (only tool narration, no turn_end) is a "no real answer" state,
   * not a success. Omit/false ⇒ exit 0 is accepted as done (the legacy
   * behaviour every other harness relies on).
   */
  requireCompletion?: boolean;
  /**
   * Is this parsed line the model's successful end of the WHOLE reply? When it
   * is, and reply text followed the last tool, the engine yields a heartbeat
   * with `replyComplete: true` at once instead of leaving the channel to wait
   * for the process to exit. Must be false for a failed or retried round.
   * Omit for no early signal.
   */
  replyComplete?: (parsed: unknown) => boolean;
  /**
   * Wall-clock cap (ms) on one parser-identified in-flight tool. The idle
   * watchdog is suspended while tools run; this separate timer bounds both
   * silent and chattery tools without replaying them through fallback.
   *
   * When omitted, defaults across all harnesses (pi, claude, codex) to
   * `Math.min(req.hardTimeoutMs ?? Infinity, Math.max(req.idleTimeoutMs * 4, 1_200_000))`,
   * bounding contiguous tool runs without productive output to ~20 minutes.
   */
  toolTimeoutMs?: number;
  /**
   * Terminal error to emit with priority over kill-cause / exit-code, e.g.
   * An adapter's mid-stream 4XX fast-fallback. Called after the loop; if it returns
   * a chunk, the engine drains the process and yields that instead.
   */
  earlyError?: () =>
    | { type: "error"; error: string; recoverable: boolean; httpStatus?: number }
    | undefined;
}

/**
 * Compute the compatibility default tool timeout bound across harnesses:
 * floored at 20 minutes (1,200,000ms), scaled with `idleTimeoutMs * 4`, and
 * capped at `hardTimeoutMs` when defined.
 */
export function defaultToolTimeoutMs(
  idleTimeoutMs: number,
  hardTimeoutMs?: number,
): number {
  return Math.min(
    hardTimeoutMs ?? Number.POSITIVE_INFINITY,
    Math.max(idleTimeoutMs * 4, 1_200_000),
  );
}

/**
 * Default thinking budget: how long PAYLOAD-LESS model activity (bare
 * heartbeats, nameless `toolcall_*` noise) may keep a turn alive with no
 * productive output. 10 minutes: long enough that a truly wedged harness is
 * caught well before the 60-min hard cap, and harmless to long reasoning
 * because a NON-EMPTY reasoning delta is classified `"productive"` by every
 * harness adapter (pi `thinking_delta`, claude `thinking_delta`, codex
 * `reasoning` item) and so re-arms the full idle window on its own.
 *
 * Do not "fix" a long-reasoning kill by removing this budget — that also lets
 * the 2026-09-16 hang (40 min on "Thinking..." with only liveness pings) and
 * issue #641 (873s of nameless `toolcall_*` noise) run to the hard cap.
 * Classify reasoning as progress instead; keep the guard for noise.
 * Override: req.thinkingTimeoutMs / config harness_thinking_timeout_s.
 */
export const DEFAULT_THINKING_TIMEOUT_MS = 600_000;

export const harnessDefaults = {
  defaultToolTimeoutMs,
};

export async function* runHarnessProcess(
  spec: HarnessProcessSpec,
): AsyncGenerator<HarnessChunk> {
  const { proc, req, harnessId } = spec;

  // IMPORTANT: The KillCoordinator must be armed BEFORE any potentially
  // blocking I/O (like stdin.write). If the child process hangs and stops
  // reading stdin, the `await stdin.end()` below will block indefinitely
  // on pipe backpressure. By arming the killer first, we ensure the hard
  // timeout still fires and kills the process group, causing the blocked
  // write to fail with EPIPE (which our catch block handles).
  const configuredToolTimeoutMs =
    req.toolTimeoutMs ?? spec.toolTimeoutMs ??
    harnessDefaults.defaultToolTimeoutMs(req.idleTimeoutMs, req.hardTimeoutMs);
  const toolTimeoutMs = Math.min(
    req.hardTimeoutMs ?? Number.POSITIVE_INFINITY,
    configuredToolTimeoutMs,
  );

  const killer = createKillCoordinator({
    proc,
    idleTimeoutMs: req.idleTimeoutMs,
    hardTimeoutMs: req.hardTimeoutMs,
    softTimeoutMs: req.softTimeoutMs,
    startupTimeoutMs: req.startupTimeoutMs,
    toolTimeoutMs,
    thinkingTimeoutMs: req.thinkingTimeoutMs ?? DEFAULT_THINKING_TIMEOUT_MS,
    signal: req.signal,
    harnessId,
  });

  // Write stdin then close. EPIPE-tolerant: a proc killed between spawn and
  // write makes stdin unwritable; we don't want that to escape before the
  // for-await loop yields the proper terminal chunk.
  if (spec.stdinPayload !== undefined) {
    try {
      // Concrete narrowing: a harness that supplies stdinPayload spawned with
      // stdin:"pipe", so proc.stdin is a FileSink (the generic Subprocess type
      // widens it to number|FileSink|undefined for the ignore/inherit cases).
      const stdin = proc.stdin as FileSink;
      stdin.write(spec.stdinPayload);
      await stdin.end();
    } catch (e) {
      log.warn(`${harnessId}.invoke stdin write failed`, {
        error: (e as Error).message,
      });
    }
  }

  // Ring buffer for stderr lines — always collecting, capped at ~20 lines
  // of ~500 chars each (~8KB worst case). Attached to error chunks so the
  // orchestrator can surface the cause in failover alerts without SSH access
  // (issue #462). Exit 0 stays quiet; non-zero exit promotes to warn level.
  const STDERR_RING_SIZE = 20;
  const STDERR_LINE_MAX = 500;
  const stderrRing: string[] = [];
  const baseOnStderrLine =
    spec.onStderrLine ??
    ((line: string) => log.debug(`${harnessId} stderr`, { text: line.slice(0, 500) }));
  const ringOnStderrLine = (line: string): void => {
    // Redact BEFORE the line becomes part of a HarnessChunk: stderrTail flows
    // into failover alerts that are broadcast over Telegram/PhantomChat and
    // persisted as assistant turns — none of those go through the logger's
    // redaction choke point, so captured lines must be redacted here (see
    // review on PR #464). Redact before truncating so a slice boundary can't
    // split a credential shape the redactor would otherwise match.
    const redacted = redactForLog(line).slice(0, STDERR_LINE_MAX);
    stderrRing.push(redacted);
    if (stderrRing.length > STDERR_RING_SIZE) stderrRing.shift();
    baseOnStderrLine(line);
  };
  // Retain the drain promise: terminal chunks must not be constructed until
  // collection has finished, or the tail on a fast-failing process is empty.
  const stderrDrained = drainStderr(
    proc.stderr as ReadableStream<Uint8Array>,
    ringOnStderrLine,
  );
  // Bounded wait: the process is dead at every terminal-chunk site, but a
  // stray grandchild holding the stderr fd could keep the stream open —
  // don't let the error path hang on that. drainStderr never rejects.
  const awaitStderrDrained = (): Promise<void> =>
    Promise.race([
      stderrDrained,
      new Promise<void>((resolve) => setTimeout(resolve, 2_000)),
    ]);

  let buffer = "";
  let finalText = "";
  let captured: Record<string, unknown> | undefined;
  // Set once the parser emits a `done` chunk — the harness's "the model
  // finished this turn" marker (pi's turn_end, codex's turn.completed). Only
  // consulted when spec.requireCompletion is set; see the exit-0 gate below.
  let sawCompletion = false;
  // Set once the parser surfaced an error chunk (terminal or recoverable).
  // The completion gate below stays quiet then: the orchestrator has already
  // failed over on that error, so a second "without a completion signal"
  // error on the same stream would only be noise (issue #598 — a result
  // envelope with is_error:true yields its own error and then exits 0).
  let sawErrorChunk = false;
  // Post-tool-text guard state (issue #598, the pi case): whether any tool
  // boundary was crossed in this stream, and whether reply text arrived after
  // the MOST RECENT one. A completed turn that ran tools but produced no text
  // after the last tool boundary is a truncated turn wearing the completion
  // marker's shape — pi can fire turn_end after a stream that died right after
  // the tool results (observed 2026-09-20: TUI turn 60642dab, two bash calls,
  // turn_end ~3s later, zero text after). Text BEFORE tools is narration and
  // must not satisfy the guard.
  let sawTool = false;
  let textAfterLastTool = false;
  // Set when a parser returns a terminal policy error (e.g. the subagent
  // tripwire). The error chunk is yielded, the subprocess is killed NOW,
  // and every line after it — same batch or later — is dropped: nothing a
  // process says after violating policy may reach the user.
  let terminalError: HarnessChunk | undefined;
  const decoder = new TextDecoder();
  // Narration-decay replay state (issue #551). Present only when the harness
  // opts in via spec.reasoningReplay — parsers that never capture reasoning
  // keep the old pure-chunk contract with zero behaviour change.
  const replay = spec.reasoningReplay
    ? new ReasoningReplay(spec.reasoningReplay)
    : undefined;

  // Translate one parsed line, feed the idle timer, fold text/done. Yields the
  // chunk for everything except `done` (whose meta is captured, not surfaced —
  // the single terminal `done` is synthesized after the loop).
  function* consume(parsed: unknown): Generator<HarnessChunk> {
    const rawBoundaries = spec.toolBoundary?.(parsed);
    const boundaries = rawBoundaries
      ? Array.isArray(rawBoundaries) ? rawBoundaries : [rawBoundaries]
      : [];
    for (const boundary of boundaries) {
      if (boundary.phase === "start") killer.toolStart(boundary.id);
      else killer.toolEnd(boundary.id);
      // Any tool boundary invalidates earlier text as the final reply: a
      // completed turn must produce text AFTER its last tool boundary
      // (issue #598). Both phases reset — a start with no end is the same
      // truncation shape as an end with no reply after it.
      sawTool = true;
      textAfterLastTool = false;
    }
    const res = spec.parseEvent(parsed);
    if (!res) return;
    let c: HarnessChunk;
    if (isReasoningCapture(res)) {
      if (res.redacted) replay?.armFallback();
      if (res.reasoning) replay?.note(res.reasoning);
      if (!res.chunk) return;
      c = res.chunk;
    } else {
      c = res;
    }
    if (c.type === "error") sawErrorChunk = true;
    if (c.type === "error" && c.terminal) {
      terminalError = c;
      killer.terminate(); // SIGTERM → grace → SIGKILL the whole group
      yield c;
      return;
    }
    killer.touch(spec.activity(parsed, c));
    // Replay bookkeeping: narration (text) and tool/progress notes reset the
    // quiet window and feed the fallback slots. Heartbeats and done/error
    // deliberately do not — only user-visible output means "not quiet".
    if (c.type === "text") replay?.visible("text", c.text);
    else if (c.type === "progress") replay?.visible("progress", c.note);
    if (c.type === "text") {
      finalText += c.text;
      textAfterLastTool = true;
    }
    if (c.type === "done") {
      captured = c.meta;
      sawCompletion = true;
      // Same conditions as the exit-0 gates below, minus the exit itself.
      if (
        !sawErrorChunk &&
        finalText.trim().length > 0 &&
        (!sawTool || textAfterLastTool) &&
        spec.replyComplete?.(parsed)
      ) {
        yield { type: "heartbeat", replyComplete: true };
      }
      return;
    }
    yield c;
  }

  const reader = (proc.stdout as ReadableStream<Uint8Array>).getReader();
  type StdoutReadResult = { done: boolean; value?: Uint8Array };
  // One cancellable tick timer for the replay race. Recreated (after clearing
  // the old) whenever the loop waits again — the deadline it targets is
  // absolute (computed from replay state), so stdout chunks that are merely
  // heartbeats do NOT push the quiet window back; only visible output and
  // emissions do (inside ReasoningReplay).
  let tickTimer: ReturnType<typeof setTimeout> | undefined;
  const clearTick = (): void => {
    if (tickTimer !== undefined) {
      clearTimeout(tickTimer);
      tickTimer = undefined;
    }
  };

  // Set once stdout reached EOF (or a policy tripwire already killed the
  // group). If the finally below runs WITHOUT it, the consumer stopped
  // reading early — the orchestrator failed over on a recoverable error chunk
  // mid-stream (claude's `server_error`), or the caller broke out — and the
  // subprocess must die with the stream. Otherwise it keeps executing tools in
  // parallel with the fallback harness (2026-09-16: claude ran 78s after
  // failover and applied the change the fallback was also applying).
  let streamFinished = false;
  try {
    let readPromise: Promise<StdoutReadResult> | undefined;
    while (true) {
      if (!readPromise) readPromise = reader.read();
      // Race the next stdout chunk against the replay deadline. When no
      // replay is configured (or nothing can ever emit again), just await
      // the read — zero new machinery on the legacy path.
      const dueIn = replay?.dueIn();
      let readResult: StdoutReadResult;
      if (replay && dueIn !== undefined) {
        const tickOrRead = await Promise.race([
          readPromise.then(
            (r) => ({ kind: "read" as const, r }),
          ),
          new Promise<{ kind: "tick" }>((resolve) => {
            tickTimer = setTimeout(
              () => resolve({ kind: "tick" }),
              Math.max(0, dueIn),
            );
          }),
        ]);
        if (tickOrRead.kind === "tick") {
          clearTick();
          const text = replay.due();
          if (text !== undefined) yield replayChunk(text);
          continue; // re-arm: either a fresh deadline or just the next read
        }
        clearTick();
        readResult = tickOrRead.r;
      } else {
        readResult = await readPromise;
      }
      readPromise = undefined;
      if (readResult.done) {
        streamFinished = true;
        break;
      }
      const chunk = readResult.value;
      // First stdout byte means the subprocess got past its startup/init
      // handshake and is alive — cancel the startup timer. Idempotent, so
      // calling it every iteration is cheap. NB: this is deliberately distinct
      // from touch(): startup measures "any output at all", while the idle
      // timer below measures "productive output". We do NOT touch() here — the
      // idle timer must measure time since last *productive* output, not since
      // last raw chunk, or synthetic heartbeats keep postponing the idle kill
      // on a wedged turn. See #123.
      killer.firstOutput();
      buffer += decoder.decode(chunk, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        const trimmed = line.trim();
        if (!trimmed) continue;
        let parsed: unknown;
        try {
          parsed = JSON.parse(trimmed);
        } catch {
          spec.onNonJsonLine?.(trimmed);
          killer.touch("productive"); // non-JSON line is real output
          // Non-JSON output is visible too — it resets the replay quiet
          // window and feeds the tool-note fallback slot.
          const note = spec.progressNoteLimit
            ? trimmed.slice(0, spec.progressNoteLimit)
            : trimmed;
          replay?.visible("progress", note);
          yield {
            type: "progress",
            note,
          };
          continue;
        }
        yield* consume(parsed);
        if (terminalError) break; // policy violation: drop the rest of the batch
      }
      if (terminalError) break; // ...and stop reading stdout entirely
    }
    if (spec.flushTail && !terminalError) {
      buffer += decoder.decode();
      const tail = buffer.trim();
      if (tail) {
        try {
          yield* consume(JSON.parse(tail));
        } catch {
          /* drop trailing partial line */
        }
      }
    }
  } finally {
    clearTick();
    // AWAITED: the fallback harness must not start until the abandoned group
    // is gone, or a SIGTERM-ignoring primary keeps acting in parallel.
    if (!streamFinished && !terminalError) await killer.abandon();
    await killer.dispose();
    // Match for-await semantics: breaking out (consumer stop, terminal error)
    // cancels the stream so a killed subprocess's pipe doesn't linger.
    void reader.cancel().catch(() => {});
  }

  // Priority order matches the old hand-written loops: a terminal policy
  // error wins over everything (its chunk was already yielded mid-loop; the
  // orchestrator has it, so just stop), then a harness-specific early
  // provider error wins over kill-cause, which wins over exit code.
  if (terminalError) {
    await proc.exited;
    return;
  }

  const early = spec.earlyError?.();
  if (early) {
    await proc.exited;
    yield early;
    return;
  }

  const errChunk = killCauseToErrorChunk(
    killer.killCause(),
    harnessId,
    req.hardTimeoutMs,
    req.idleTimeoutMs,
    req.startupTimeoutMs,
    killer.toolWasInFlightAtKill(),
    req.softTimeoutMs,
  );
  if (errChunk) {
    await awaitStderrDrained();
    yield { ...errChunk, stderrTail: stderrRing.length > 0 ? stderrRing : undefined };
    return;
  }

  const code = await proc.exited;
  const signalCode = (proc as { signalCode?: string | null }).signalCode ?? undefined;
  if (code !== 0) {
    // Host shutdown, not a harness fault. systemd (and `phantombot restart`)
    // SIGTERMs the whole cgroup, so an in-flight harness child dies with
    // 143 while phantombot is on its way down. The old code classified that
    // as a recoverable harness error, which made the orchestrator spawn a
    // FALLBACK harness mid-shutdown — a fresh subprocess that burns paid
    // provider tokens for a reply nobody will ever receive, and then dies
    // with 143 itself. Observed on Robbie: 5 restarts in one day, each one
    // manufacturing a phantom failover. Mark it terminal so the chain stops.
    //
    // Deliberately NOT including SIGKILL/137: that is the OOM killer at
    // least as often as it is a shutdown, and an OOM is a real failure the
    // owner should see reported rather than silently swallowed.
    if (isShutdownExit(signalCode, code)) {
      await awaitStderrDrained();
      yield {
        type: "error",
        error: `${harnessId} terminated by ${signalCode ?? "SIGTERM"} (host shutting down)`,
        recoverable: false,
        exitCode: code,
        ...(signalCode ? { signalCode } : {}),
        stderrTail: stderrRing.length > 0 ? stderrRing : undefined,
      };
      return;
    }
    await awaitStderrDrained();
    // A dead harness is not debug-level — promote the stderr tail to warn
    // so it is visible in the journal without SSH (issue #462).
    if (stderrRing.length > 0) {
      log.warn(`${harnessId} exited with code ${code} — stderr tail`, {
        lines: stderrRing,
      });
    }
    const stderrText = stderrRing.join("\n");
    // Issue #559 (review on #561): a provider that says how long to wait
    // gets its window honored, not the jittered ladder. The stderr tail is
    // the only place a CLI-subprocess harness surfaces the provider's
    // Retry-After — claude's synthetic envelope and pi's exit code carry
    // no structured hint of their own.
    // A duration hint wins when present. Failing that, a rate-limited harness
    // may have given a wall-clock deadline instead ("try again at 8:58 PM" —
    // codex's subscription-quota wording). That form is only consulted when
    // the failure actually classifies as a rate limit, so an unrelated time
    // string in a stack trace cannot bench a healthy harness for hours.
    const exitError = `${harnessId} exited with code ${code}`;
    const retryAfterMs =
      parseRetryAfterMs(stderrText) ??
      (classifyFailure(exitError, undefined, stderrText) === "rate_limit"
        ? parseRetryDeadlineMs(stderrText)
        : undefined);
    yield {
      type: "error",
      error: `${harnessId} exited with code ${code}${signalCode ? ` (${signalCode})` : ""}`,
      // 127 = command not found — terminal. Anything else (rate limits,
      // network blips, transient model errors) is recoverable so the
      // orchestrator tries the next harness.
      recoverable: code !== 127,
      exitCode: code,
      ...(signalCode ? { signalCode } : {}),
      stderrTail: stderrRing.length > 0 ? stderrRing : undefined,
      ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
    };
    return;
  }

  // Completion gate (opt-in via spec.requireCompletion): an exit-0 run that
  // never emitted the harness's completion marker (pi's turn_end, claude's
  // result envelope, codex's turn.completed) is a "stopped mid-turn" state,
  // not a finished answer — the accumulated text is only partial output /
  // tool narration. Yield a recoverable error so the orchestrator falls
  // through to the next harness instead of storing the fragment as the reply.
  // See issues #352 and #598. Note `finalText` may be non-empty here (narration
  // IS text), so the existing empty-done fall-through in runWithFallback
  // cannot catch this case — the completion marker can.
  if (spec.requireCompletion && !sawCompletion) {
    await awaitStderrDrained();
    // A parser error chunk was already surfaced on this stream (e.g. a
    // result envelope with is_error:true, or a mid-stream api error): the
    // orchestrator has already failed over on it. Stay quiet — a second
    // error would be noise, and a done would lie (issue #598).
    if (!sawErrorChunk) {
      yield {
        type: "error",
        error: `${harnessId} exited 0 without a completion signal (only partial/tool output — likely stopped mid-turn)`,
        recoverable: true,
        stderrTail: stderrRing.length > 0 ? stderrRing : undefined,
      };
    }
    return;
  }

  // Post-tool-text guard (issue #598, the pi case): the completion marker
  // fired and the turn exited 0, BUT the stream ran tools and never produced
  // reply text after the last tool boundary — the model's stream died right
  // after the tool results and pi treated the truncated turn as finished
  // (turn_end still fires; observed on the TUI twice on 2026-09-20). The
  // pre-tool text is narration, not an answer: storing it as the reply is
  // exactly the bug. Same contract as the gate above — recoverable, so the
  // orchestrator retries/falls through, and quiet when an error chunk was
  // already surfaced so we never report one truncation twice. Only applies
  // to gated harnesses (requireCompletion); the legacy exit-0-accepts-done
  // harnesses keep their old contract.
  if (
    spec.requireCompletion && sawCompletion && sawTool && !textAfterLastTool
  ) {
    await awaitStderrDrained();
    if (!sawErrorChunk) {
      yield {
        type: "error",
        error: `${harnessId} completed without reply text after its last tool call (likely stopped mid-turn)`,
        recoverable: true,
        stderrTail: stderrRing.length > 0 ? stderrRing : undefined,
      };
    }
    return;
  }

  yield {
    type: "done",
    finalText,
    meta: spec.buildDoneMeta(finalText, captured),
  };
}

/**
 * Did this subprocess die because the host asked everything to stop?
 *
 * Bun surfaces a signal death two ways depending on how the child was
 * reaped — `signalCode` ("SIGTERM"), or the shell convention of 128+signum
 * in the exit code — so both are checked. Only the "please stop" signals
 * count: SIGTERM (systemd stop/restart, `phantombot restart`), SIGINT
 * (Ctrl-C) and SIGHUP (terminal went away).
 *
 * Note this is only ever consulted when the kill coordinator did NOT fire —
 * our own timeout/abort kills are classified earlier from `killCause()`, so
 * reaching here with a signal means it came from OUTSIDE phantombot.
 *
 * Exported for testing.
 */
export function isShutdownExit(
  signalCode: string | undefined,
  code: number,
): boolean {
  if (signalCode === "SIGTERM" || signalCode === "SIGINT" || signalCode === "SIGHUP") {
    return true;
  }
  return code === 143 || code === 130 || code === 129;
}
