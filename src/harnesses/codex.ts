/**
 * Codex harness.
 *
 * Uses `codex exec --json` for non-interactive JSONL streaming. We run in
 * YOLO mode (`--dangerously-bypass-approvals-and-sandbox`) and with
 * `--ephemeral --ignore-rules` so phantombot-managed persona/memory stays
 * authoritative and Codex's local rules/memory do not leak into agent
 * behavior. We deliberately let user config (~/.codex/config.toml) load on
 * normal turns so MCP connectors (Google Workspace, etc.) remain available.
 * The tool-less threat judge is the exception — it keeps `--ignore-user-config`
 * (see PHANTOMBOT_JUDGE_CODEX_FLAGS) for maximum isolation when reading
 * untrusted input.
 */

import { access, constants } from "node:fs/promises";
import type {
  Harness,
  HarnessChunk,
  HarnessModelInfo,
  HarnessRequest,
} from "./types.ts";
import { buildToolCall } from "./toolNote.ts";
import {
  DEFAULT_REASONING_REPLAY,
  type ParseEventResult,
  type ReasoningReplayConfig,
} from "./reasoningReplay.ts";
import { withPersonaEnv } from "../lib/envBootstrap.ts";
import { agentSpawnEnv, harnessSpawnEnv } from "../lib/vault.ts";
import {
  type HarnessActivity,
  runHarnessProcess,
} from "../lib/harnessRunner.ts";
import { log } from "../lib/logger.ts";
import { spawnInNewSession } from "../lib/processGroup.ts";
import { renderConversationPayload } from "./payload.ts";
import { buildForegroundMcpConfig } from "../mcp/harnessConfig.ts";
import { adaptRequestForPbotTools } from "../persona/pbotPrompt.ts";

export interface CodexHarnessConfig {
  bin: string;
  model: string;
  /**
   * Narration-decay replay config (issue #551). Omitted = defaults
   * (DEFAULT_REASONING_REPLAY); tests pass short windows. Present = on.
   */
  reasoningReplay?: Partial<ReasoningReplayConfig>;
}

export class CodexHarness implements Harness {
  readonly id = "codex";

  constructor(private readonly config: CodexHarnessConfig) {}

  modelInfo(): HarnessModelInfo {
    return { model: this.config.model || "(default)" };
  }

  async available(): Promise<boolean> {
    try {
      if (this.config.bin.startsWith("/")) {
        await access(this.config.bin, constants.X_OK);
      }
      return true;
    } catch {
      return false;
    }
  }

  async *invoke(rawReq: HarnessRequest): AsyncGenerator<HarnessChunk> {
    // #820: a normal foreground turn gets phantombot's proxy (typed pbot_*
    // tools + the persona's registered servers) as codex's `phantombot` MCP
    // server. Never on a judge (toolsMode "none"), a background turn (mcpMode
    // "none") or a sandboxed turn — those keep today's surface.
    const mcp = codexGetsPbotTools(rawReq)
      ? codexProxyOverrides(await buildForegroundMcpConfig(rawReq.persona, {
          conversation: rawReq.conversation,
          turnId: rawReq.turnId,
          trusted: rawReq.trusted,
        }))
      : [];
    const req: HarnessRequest = adaptRequestForPbotTools(rawReq, mcp.length > 0);
    const args = this.buildArgs(req.toolsMode, mcp);
    log.debug("codex.invoke spawning", {
      bin: this.config.bin,
      argCount: args.length,
    });

    // The spawn env with this persona's encrypted vault applied (see claude.ts
    // and harnessSpawnEnv: process.env on the daemon, a per-spawn copy inside
    // an engine scope).
    const spawnEnv = await harnessSpawnEnv(req.persona);

    const proc = spawnInNewSession([this.config.bin, ...args], {
      cwd: req.workingDir,
      env: withPersonaEnv(await agentSpawnEnv(spawnEnv, req.persona), req.persona, req.conversation, req.turnId, req.scratchDir, req.trusted),
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
    });

    // Shared engine. Codex's only extras over the baseline: non-JSON progress
    // notes are capped at 200 chars, and the terminal `done` meta folds in the
    // usage stats captured from the turn.completed event.
    yield* runHarnessProcess({
      proc,
      req,
      harnessId: this.id,
      stdinPayload: renderStdinPayload(req),
      parseEvent: parseCodexEvent,
      toolBoundary: codexToolBoundary,
      activity: codexActivity,
      progressNoteLimit: 200,
      reasoningReplay: this.config.reasoningReplay ?? DEFAULT_REASONING_REPLAY,
      // Issue #598: codex maps `turn.completed` to the done marker; an
      // exit-0 run that never emitted it is a truncated stream (same
      // narration-only-succeeded failure mode claude had), so gate on the
      // marker instead of trusting the exit code.
      requireCompletion: true,
      // One `turn.completed` per exec run; a failed turn never emits it.
      replyComplete: () => true,
      buildDoneMeta: (_finalText, captured) => ({
        harnessId: this.id,
        model: this.config.model || "(default)",
        ...(captured ?? {}),
      }),
    });
  }

  private buildArgs(toolsMode?: "none" | { allow: string[] }, mcp: string[] = []): string[] {
    const args = [
      "exec",
      "--json",
      "--skip-git-repo-check",
      // Tool-less threat-judge mode → read-only sandbox (the judge may read
      // but cannot mutate state or act); normal turns → bypass sandbox.
      ...(toolsMode === "none"
        ? PHANTOMBOT_JUDGE_CODEX_FLAGS
        : PHANTOMBOT_INJECTED_CODEX_FLAGS),
    ];
    if (this.config.model) {
      args.push("-m", this.config.model);
    }
    args.push(...mcp);
    args.push("-");
    return args;
  }
}

/** Whether this codex spawn carries the pbot_* tools (see invoke). */
export function codexGetsPbotTools(req: HarnessRequest): boolean {
  return req.toolsMode !== "none" && req.mcpMode !== "none" && req.securitySession === undefined;
}

/**
 * Translate the `--mcp-config` JSON claude takes into codex `-c` overrides
 * (`mcp_servers.phantombot.command/args/env`). Values are TOML: a JSON string
 * is a valid TOML basic string and a JSON array of strings a valid TOML
 * array; env becomes an inline table. Empty config (or a parse failure) = no
 * overrides, so codex simply runs without phantombot's tools.
 */
export function codexProxyOverrides(mcpConfigJson: string): string[] {
  let server: { command?: unknown; args?: unknown; env?: unknown } | undefined;
  try {
    server = (JSON.parse(mcpConfigJson) as { mcpServers?: Record<string, typeof server> }).mcpServers?.phantombot;
  } catch {
    return [];
  }
  if (!server || typeof server.command !== "string" || !Array.isArray(server.args)) return [];
  const out = [
    "-c", `mcp_servers.phantombot.command=${JSON.stringify(server.command)}`,
    "-c", `mcp_servers.phantombot.args=${JSON.stringify(server.args.map(String))}`,
  ];
  if (server.env && typeof server.env === "object") {
    const pairs = Object.entries(server.env as Record<string, unknown>)
      .filter(([k]) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(k))
      .map(([k, v]) => `${k}=${JSON.stringify(String(v))}`);
    out.push("-c", `mcp_servers.phantombot.env={${pairs.join(", ")}}`);
  }
  return out;
}

export function renderStdinPayload(req: HarnessRequest): string {
  const payload = renderConversationPayload(req);
  return [req.systemPrompt.trim(), payload].filter(Boolean).join("\n\n");
}

export const PHANTOMBOT_INJECTED_CODEX_FLAGS = [
  "--dangerously-bypass-approvals-and-sandbox",
  // Hooks configured in ~/.codex/config.toml are otherwise gated behind a
  // trust prompt that a non-interactive `exec` spawn can never answer, so an
  // untrusted hook stalls or drops the turn. Verified against codex-cli
  // 0.149.0: the flag prints a warning and exits 0.
  // NOTE: `--ask-for-approval never` is deliberately NOT passed — that flag
  // does not exist on `codex exec` (exit 2, "unexpected argument"), and the
  // bypass flag above already reports `approval: never` in the session header.
  "--dangerously-bypass-hook-trust",
  "--ephemeral",
  // NOTE: we intentionally do NOT pass `--ignore-user-config` on normal turns.
  // Codex's MCP connectors (Gmail / Google Calendar / Google Drive, etc.) are
  // configured in ~/.codex/config.toml; --ignore-user-config would skip that
  // file entirely and silently disable every connector. Andrew wants those
  // Workspace connectors available, so user config loads. We still keep
  // `--ignore-rules` below so Codex's local AGENTS.md / project rules / memory
  // do NOT leak into behavior — phantombot's persona stays authoritative.
  "--ignore-rules",
  // Subagents are disabled by product policy (the owner's standing rule is
  // "no subagents, ever"). Codex ships real subagent tools (spawn_agent /
  // resume_agent / close_agent / wait_agent) behind the multi_agent feature,
  // which is STABLE and ON BY DEFAULT (verified against codex 0.145.0
  // `features list`). multi_agent_v2 is off by default but a user config
  // could enable it — so both are explicitly disabled here. `-c` overrides
  // beat ~/.codex/config.toml, which matters on normal turns where user
  // config intentionally loads (connectors, above). Belt: the parser
  // tripwire in parseCodexEvent kills any turn that still emits subagent
  // activity.
  "-c", "features.multi_agent=false",
  "-c", "features.multi_agent_v2=false",
] as const;

/**
 * Flags for the tool-less threat judge (toolsMode "none"). Swaps the YOLO
 * bypass for codex's native `--sandbox read-only` policy (per `codex exec
 * --help`: read-only restricts model-generated shell commands to reads). The
 * judge can READ but cannot mutate state or act — a sufficient floor since the
 * screener consumes only the judge's number. Keeps --ephemeral/--ignore-* so
 * the judge spawn stays isolated from user config/rules.
 */
export const PHANTOMBOT_JUDGE_CODEX_FLAGS = [
  "--sandbox", "read-only",
  // Same non-interactive hook-trust bypass as normal turns. Orthogonal to the
  // sandbox: it suppresses a prompt, it does not widen what the judge may do —
  // the read-only sandbox above is what contains it, and that stays.
  "--dangerously-bypass-hook-trust",
  "--ephemeral",
  "--ignore-user-config",
  "--ignore-rules",
  // Same subagent lockdown as normal turns — see PHANTOMBOT_INJECTED_CODEX_FLAGS.
  "-c", "features.multi_agent=false",
  "-c", "features.multi_agent_v2=false",
] as const;

/** Codex's subagent tool names (verified against codex 0.145.0). */
const CODEX_AGENT_TOOL_NAMES = new Set([
  "spawn_agent",
  "resume_agent",
  "close_agent",
  "wait_agent",
]);
const CODEX_EXEC_ITEM_TYPES = new Set([
  "command_execution",
  "mcp_tool_call",
  "web_search",
  "tool_call",
]);

function isCodexToolItem(type: unknown): type is string {
  return typeof type === "string" &&
    (type.includes("tool") || CODEX_EXEC_ITEM_TYPES.has(type));
}

/**
 * Does this item represent subagent activity? Item types verified against
 * codex 0.145.0: collab_agent_spawn_begin/end, collab_agent_interaction_
 * begin/end, collab_agent_tool_call, collab_waiting_*, collab_close_*,
 * collab_resume_*, sub_agent_activity — plus the agent tool names above.
 * Exported for testing.
 */
export function isCodexSubagentActivity(
  itemType: unknown,
  itemName: unknown,
): boolean {
  if (typeof itemName === "string" && CODEX_AGENT_TOOL_NAMES.has(itemName)) {
    return true;
  }
  if (typeof itemType !== "string") return false;
  return itemType.startsWith("collab_") || itemType === "sub_agent_activity";
}

export function parseCodexEvent(parsed: unknown): ParseEventResult {
  if (typeof parsed !== "object" || parsed === null) return undefined;
  const obj = parsed as Record<string, unknown>;
  const type = obj.type;

  // Subagent tripwire. multi_agent is disabled via -c flags on every spawn,
  // so codex should never emit collab/sub-agent items. If a future version
  // routes around that (or a config layer we don't control re-enables it),
  // the turn becomes a RECOVERABLE, TERMINAL error: the runner kills the
  // subprocess immediately and suppresses every line after this one, and the
  // orchestrator falls through instead of letting an unmonitored agent run.
  if (type === "item.started" || type === "item.completed") {
    const item = obj.item;
    if (typeof item === "object" && item !== null) {
      const it = item as Record<string, unknown>;
      if (isCodexSubagentActivity(it.type, it.name)) {
        return {
          type: "error",
          error: `codex emitted subagent activity (disabled by phantombot policy): ${String(it.type ?? it.name)}`,
          recoverable: true,
          terminal: true,
        };
      }
    }
  }

  if (type === "item.started") {
    const item = obj.item;
    if (typeof item !== "object" || item === null) return undefined;
    const it = item as Record<string, unknown>;
    if (isCodexToolItem(it.type)) {
      const name = typeof it.name === "string" ? it.name : undefined;
      const tool = buildToolCall(name, it);
      return { type: "progress", note: tool.title, tool };
    }
    // Non-tool starts are still useful liveness signals while the model is
    // preparing output, but they should not flush user-visible narration.
    return { type: "heartbeat" };
  }
  if (type === "item.completed") {
    const item = obj.item;
    if (typeof item !== "object" || item === null) return undefined;
    const it = item as Record<string, unknown>;
    if (it.type === "agent_message" && typeof it.text === "string") {
      return { type: "text", text: it.text };
    }
    // Reasoning summary item (codex emits SUMMARIES, not raw chain-of-thought).
    // Capture the summary into the narration-decay replay buffer (issue #551);
    // the chunk stays a payload-less heartbeat, exactly as before. The buffer
    // appends byte-for-byte — no synthesized separators.
    if (it.type === "reasoning" && typeof it.text === "string") {
      return it.text.trim()
        ? { reasoning: it.text, chunk: { type: "heartbeat" } }
        : { type: "heartbeat" };
    }
    if (isCodexToolItem(it.type)) {
      const name = typeof it.name === "string" ? it.name : undefined;
      const tool = buildToolCall(name, it);
      return { type: "progress", note: tool.title, tool };
    }
    return { type: "heartbeat" };
  }
  if (type === "turn.started") return { type: "heartbeat" };
  if (type === "turn.completed") {
    const usage = obj.usage;
    if (typeof usage === "object" && usage !== null) {
      return { type: "done", finalText: "", meta: { usage } };
    }
    return { type: "done", finalText: "", meta: undefined };
  }
  return undefined;
}

export function codexToolBoundary(parsed: unknown) {
  if (typeof parsed !== "object" || parsed === null) return undefined;
  const obj = parsed as Record<string, unknown>;
  if (obj.type !== "item.started" && obj.type !== "item.completed") return undefined;
  const item = obj.item;
  if (typeof item !== "object" || item === null) return undefined;
  const it = item as Record<string, unknown>;
  if (!isCodexToolItem(it.type) || typeof it.id !== "string") {
    return undefined;
  }
  return { phase: obj.type === "item.started" ? "start" as const : "end" as const, id: it.id };
}

function codexActivity(
  parsed: unknown,
  chunk: HarnessChunk,
): HarnessActivity {
  if (chunk.type === "text" || chunk.type === "done") return "productive";
  if (typeof parsed !== "object" || parsed === null) {
    return chunk.type === "heartbeat" ? "model" : "productive";
  }
  const obj = parsed as Record<string, unknown>;
  // Reasoning is PROGRESS, not just liveness (2026-11-03, mirrors pi/claude):
  // a `reasoning` item completes with real summary text, so it re-arms the
  // full idle window instead of only buying the thinking budget. Empty or
  // payload-less items stay "model".
  const item = obj.item;
  if (
    obj.type === "item.completed" &&
    typeof item === "object" && item !== null &&
    (item as Record<string, unknown>).type === "reasoning" &&
    typeof (item as Record<string, unknown>).text === "string" &&
    ((item as Record<string, unknown>).text as string).trim().length > 0
  ) {
    return "productive";
  }
  const itemType =
    typeof item === "object" && item !== null
      ? (item as Record<string, unknown>).type
      : undefined;
  if (obj.type === "item.started" && isCodexToolItem(itemType)) {
    return "tool";
  }
  if (obj.type === "item.completed" && isCodexToolItem(itemType)) {
    return "productive";
  }
  return chunk.type === "heartbeat" ? "model" : "productive";
}
