import { inheritedTaskCancellation } from "../security/taskCancellation.ts";
/**
 * `phantombot ask <prompt>` — fire a single prompt through the same
 * persona + harness chain that backs the long-running `run` listener,
 * print the assistant's final reply to stdout, and exit.
 *
 * Designed for callers that want Robbie's brain as a one-shot tool:
 *   - the voice agent's old `ask_robbie` relay (formerly an HTTP POST to
 *     OpenClaw on 127.0.0.1:18789);
 *   - shell scripts and other local tooling that want a quick answer
 *     without standing up a Telegram conversation.
 *
 * Defaults to `--no-history`, so each invocation is stateless. The
 * persona files (SOUL.md, IDENTITY.md, MEMORY.md, etc.) are still loaded
 * into the system prompt every call — only the rolling conversation
 * history is suppressed. Pass `--history` plus `--conversation <id>` to
 * thread asks together (e.g. for a multi-turn debugging session).
 *
 * Output is the FINAL assistant text only — no progress chatter, no
 * tool-call traces, no trailing newline beyond what the harness emits.
 * That keeps `phantombot ask` cleanly composable with shell pipes and
 * `child_process.exec` callers.
 *
 * Exit codes:
 *   0  success
 *   1  generic failure (lock contention, harness chain produced no text)
 *   2  configuration error (no harnesses, persona missing, missing prompt)
 */

import { defineCommand } from "citty";
import { existsSync } from "node:fs";
import { homedir } from "node:os";

import {
  type Config,
  personaDir,
  loadConfigForPersona,
  resolvePersona,
} from "../config.ts";
import { buildHarnessChain } from "../harnesses/buildChain.ts";
import { resolveHarnessBinsForConfig } from "../lib/harnessAvailability.ts";
import type { Harness } from "../harnesses/types.ts";
import type { WriteSink } from "../lib/io.ts";
import { openMemoryStore, type MemoryStore } from "../memory/store.ts";
import { runTurn } from "../orchestrator/turn.ts";
import { makeRetriever } from "../orchestrator/retrieval.ts";
import { makeTurnIndexer } from "../orchestrator/turnIndexer.ts";
import {
  makeDurableFactPuller,
  requestFactExtractionIfEnabled,
} from "../orchestrator/durableFacts.ts";
import { makeScreener, type ScreenVerdict } from "../orchestrator/screen.ts";

export interface RunAskInput {
  /** The user prompt. Required. */
  prompt: string;
  /** Override the persona. Default: PHANTOMBOT_PERSONA env, then config.defaultPersona. */
  persona?: string;
  /** Conversation key for history scoping. Default "cli:ask". */
  conversation?: string;
  /** Persist + load history for this conversation. Default false (stateless). */
  history?: boolean;
  /**
   * Stream assistant text to `out` as `text` chunks arrive, instead of
   * buffering and writing the final reply at the end. Lets downstream
   * consumers (e.g. the voice agent's Twilio relay) start TTS on the
   * first sentence while the rest is still being generated.
   *
   * Tool-call chatter never reaches us as `text` chunks — runTurn
   * surfaces those as `progress`/`heartbeat` — so streaming is safe:
   * what hits stdout is exactly the assistant's spoken reply.
   */
  stream?: boolean;
  /** Test injection points. */
  config?: Config;
  memory?: MemoryStore;
  harnesses?: Harness[];
  /**
   * Override the threat screen (test injection). Production leaves this
   * undefined and a real screener is built from the harness chain. Tests that
   * exercise ask MECHANICS (not screening) inject a pass-through here so the
   * fake harness isn't invoked twice (once as judge, once as the turn).
   */
  screen?: (
    content: string,
    signal?: AbortSignal,
  ) => Promise<ScreenVerdict | undefined>;
  out?: WriteSink;
  err?: WriteSink;
  signal?: AbortSignal;
}

export async function runAsk(input: RunAskInput): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;

  const prompt = input.prompt?.trim();
  if (!prompt) {
    err.write("phantombot ask: empty prompt\n");
    return 2;
  }

  // Target persona first, THEN its effective config (phantombot#439). `ask`
  // is the documented way a poller or script wakes a NON-default persona; on
  // the default layer it would answer with the wrong harness chain, voice and
  // retrieval policy.
  let { config, persona } = input.config
    ? {
        config: input.config,
        persona: resolvePersona(input.persona, input.config),
      }
    : await loadConfigForPersona(input.persona);
  const agentDir = personaDir(config, persona);
  if (!existsSync(agentDir)) {
    err.write(
      `phantombot ask: persona '${persona}' not found at ${agentDir}\n`,
    );
    return 2;
  }

  // Resolve harness binaries against the live filesystem like `run` does, so
  // an `ask` invoked from a systemd context (e.g. a command-task that shells
  // out to `phantombot ask`) doesn't hit `exit 127` on a PATH-relative `pi`
  // that lives outside the unit's narrow Environment=PATH (issue #181 §1).
  let harnesses = input.harnesses;
  if (!harnesses) {
    ({ config } = await resolveHarnessBinsForConfig(config, { err }));
    harnesses = buildHarnessChain(config, err, persona);
  }
  if (harnesses.length === 0) {
    err.write(
      "phantombot ask: no harnesses configured. Run `phantombot harness` to pick at least one.\n",
    );
    return 2;
  }

  const memory =
    input.memory ?? (await openMemoryStore(config.memoryDbPath));
  const ownsMemory = !input.memory;

  const stream = input.stream === true;
  // Two distinct accumulators on purpose:
  //   `streamedText`  — exactly what we wrote to `out` in stream mode
  //                     (concatenation of `chunk.text` deltas).
  //   `harnessFinal`  — the harness's authoritative `chunk.finalText`,
  //                     which may be reformatted vs the deltas.
  // Non-stream mode writes `harnessFinal` at the end; stream mode has
  // already flushed `streamedText`. The trailing-newline check must
  // consult whichever string was actually emitted, otherwise we can
  // either drop a needed newline or append a redundant one.
  let streamedText = "";
  let harnessFinal = "";
  let succeeded = false;
  const conversation = input.conversation ?? "cli:ask";
  try {
    // Security perimeter: `phantombot ask` NEVER sets `trusted`. It is
    // the entry point for untrusted callers — the email/Plane poller, the
    // voice agent's relay, scripts, future apps — so it must fail closed.
    // runTurn defaults `trusted` to false, so the content is screened by
    // the tool-less threat judge (below) before any capable harness sees
    // it. The ONLY trust origin is the Telegram adapter's allow-listed
    // principal check. Do not add a `--trusted` flag here; that would be a
    // perimeter bypass.
    for await (const chunk of runTurn({
      persona,
      conversation,
      userMessage: prompt,
      taskCancellation: await inheritedTaskCancellation(persona, input.signal),
      agentDir,
      // Interactive surface: the owner asks for work on repos all over their
      // home dir, so home stays the cwd. Explicit since #387 removed the
      // silent homedir() default in runTurn.
      workingDir: homedir(),
      harnesses,
      memory,
      idleTimeoutMs: config.harnessIdleTimeoutMs,
      hardTimeoutMs: config.harnessHardTimeoutMs,
      softTimeoutMs: config.harnessSoftTimeoutMs,
      nudgeCap: config.harnessNudgeCap,
      toolTimeoutMs: config.harnessToolTimeoutMs,
      thinkingTimeoutMs: config.harnessThinkingTimeoutMs,
      promptCache: config.promptCache,
      noHistory: !input.history,
      // Instinct layer: auto-retrieve relevant memory/kb, but only for
      // conversational asks (history on). One-shot, no-history asks are
      // typically scripted/programmatic — skip the embed round-trip there.
      retrieve: input.history
        ? makeRetriever(config, persona, agentDir, conversation)
        : undefined,
      indexTurns: input.history
        ? makeTurnIndexer(config, persona, conversation, memory)
        : undefined,
      // Durable facts — same conversational-only gating as retrieval: a
      // scripted one-shot ask has no window to age out of and no prompt to
      // enrich. READ half (pure SQL pull) + WRITE half (extract-at-cliff).
      pullFacts: input.history
        ? makeDurableFactPuller(config, persona, conversation, memory)
        : undefined,
      // #626 — NEVER extract in-process here: ask is a oneshot whose exit
      // closes the shared SQLite handle under the fire-and-forget
      // extraction, silently dropping the facts. The awaited enqueue after
      // the turn hands the pass to the daemon's drain loop instead.
      extractFacts: false,
      // Threat screen. `ask` is always untrusted, so every turn is judged
      // by the tool-less classifier (running on the chain's claude harness)
      // before the harness runs. runTurn only consults this when
      // trusted !== true (always the case here). If the chain has no harness
      // to judge with, the screener HOLDS — same posture as a judge outage
      // (issue #663).
      screen:
        input.screen ??
        makeScreener(config, persona, conversation, harnesses, memory),
      // Streaming consumers benefit from pre-tool narration: the
      // assistant's intent sentence flushes to stdout before the
      // tool's silence begins. Non-streaming consumers see the whole
      // reply at the end anyway, so narration is just bloat there.
      // `phantombot ask --stream` is also what the voice agent's
      // Twilio relay calls into — Twilio gets the same benefit for
      // free, no Twilio-specific code path needed.
      toolNarration: stream,
      signal: input.signal,
    })) {
      if (chunk.type === "text") {
        if (stream) {
          // Flush each text chunk straight to stdout as it lands.
          // text chunks are guaranteed assistant-spoken text only —
          // tool calls / chain-of-thought come through as
          // progress/heartbeat and are dropped here, same as
          // non-stream mode.
          out.write(chunk.text);
          streamedText += chunk.text;
        }
      }
      if (chunk.type === "done") {
        harnessFinal = chunk.finalText;
        succeeded = true;
      }
    }
  } catch (e) {
    err.write(`phantombot ask: ${(e as Error).message}\n`);
    if (ownsMemory) await memory.close();
    return 1;
  }

  // #626 — hand eviction-cliff extraction to the daemon drain. AWAITED (a
  // plain INSERT) so the request is durable BEFORE the handle closes — the
  // guarantee the old fire-and-forget extraction could not give. A failed
  // enqueue FAILS THE COMMAND (exit 1): permanent silent loss is the bug.
  if (input.history) {
    try {
      await requestFactExtractionIfEnabled(
        config,
        persona,
        conversation,
        memory,
      );
    } catch (e) {
      err.write(
        `phantombot ask: durable-facts extraction enqueue failed: ${(e as Error).message}\n`,
      );
      if (ownsMemory) await memory.close();
      return 1;
    }
  }

  if (ownsMemory) await memory.close();

  if (!succeeded) {
    err.write("phantombot ask: harness chain produced no final reply\n");
    return 1;
  }

  if (!stream) {
    out.write(harnessFinal);
  }
  // Trail a newline if the emitted text didn't, so shell consumers
  // don't get a half-line at the prompt. Idempotent. Crucially, in
  // stream mode we check what we actually streamed (`streamedText`)
  // rather than the harness's reformatted `finalText` — the two can
  // disagree, and only what we wrote determines whether stdout ends
  // on a newline.
  const emitted = stream ? streamedText : harnessFinal;
  if (!emitted.endsWith("\n")) out.write("\n");
  return 0;
}

export default defineCommand({
  meta: {
    name: "ask",
    description:
      "Run one prompt through the persona and harness chain and print the reply.",
  },
  args: {
    prompt: {
      type: "positional",
      // Not `required`: citty parses a bare "-" as an option, so the stdin
      // marker never arrives here. promptSource() reads it from rawArgs.
      required: false,
      description:
        'The prompt to send. Quote it if it has spaces. Pass "-" (or pipe stdin and omit it) to read from stdin instead.',
    },
    persona: {
      type: "string",
      description:
        "Persona name to use. Default: PHANTOMBOT_PERSONA env, then the configured default persona.",
    },
    conversation: {
      type: "string",
      description:
        'Conversation key for history scoping (default: "cli:ask"). Only meaningful with --history.',
    },
    history: {
      type: "boolean",
      description:
        "Persist this turn and load prior turns for the conversation. Default off (stateless).",
      default: false,
    },
    stream: {
      type: "boolean",
      description:
        "Stream assistant text to stdout as chunks arrive (lower latency for downstream consumers).",
      default: false,
    },
  },
  async run({ args, rawArgs }) {
    const source = promptSource(
      args.prompt === undefined ? undefined : String(args.prompt),
      rawArgs ?? [],
      Boolean(process.stdin.isTTY),
    );
    if (source.kind === "missing") {
      process.stderr.write(
        'phantombot ask: missing PROMPT. Pass it as an argument, or "-" / a pipe to read stdin.\n',
      );
      process.exitCode = 2;
      return;
    }
    let prompt = source.kind === "arg" ? source.prompt : "";
    if (source.kind === "stdin") {
      try {
        prompt = await readAllStdin();
      } catch (e) {
        process.stderr.write(`phantombot ask: ${(e as Error).message}\n`);
        process.exitCode = 2;
        return;
      }
    }
    process.exitCode = await runAsk({
      prompt,
      persona: args.persona ? String(args.persona) : undefined,
      conversation: args.conversation ? String(args.conversation) : undefined,
      history: Boolean(args.history),
      stream: Boolean(args.stream),
    });
  },
});

export type PromptSource =
  | { kind: "arg"; prompt: string }
  | { kind: "stdin" }
  | { kind: "missing" };

/**
 * Where `ask` takes its prompt from. "-" means stdin, whether citty kept it as
 * the positional (after `--`) or swallowed it as an option (a bare `-` before
 * `--`, seen only in rawArgs). With no prompt at all, a piped stdin is the
 * prompt (`echo hi | phantomyard-ai -p --persona kai`); a terminal is not.
 */
export function promptSource(
  prompt: string | undefined,
  rawArgs: readonly string[],
  stdinIsTTY: boolean,
): PromptSource {
  if (prompt === "-") return { kind: "stdin" };
  if (prompt !== undefined) return { kind: "arg", prompt };
  const end = rawArgs.indexOf("--");
  const options = end === -1 ? rawArgs : rawArgs.slice(0, end);
  if (options.includes("-")) return { kind: "stdin" };
  return stdinIsTTY ? { kind: "missing" } : { kind: "stdin" };
}

/**
 * Read all of stdin to a string. Refuses to read from a TTY — if the
 * caller asked for `-` but stdin isn't piped, we'd hang forever waiting
 * for an EOF that only arrives on Ctrl-D. Failing fast with a clear
 * message is friendlier than a silent hang. (Flagged by Kai in PR #71.)
 */
export async function readAllStdin(
  stdin: NodeJS.ReadStream = process.stdin,
): Promise<string> {
  if (stdin.isTTY) {
    throw new Error(
      'cannot read prompt from "-": stdin is a TTY. ' +
        'Pipe input (e.g. `echo "hi" | phantombot ask -`) ' +
        "or pass the prompt as an argument.",
    );
  }
  const chunks: Buffer[] = [];
  for await (const chunk of stdin) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}
