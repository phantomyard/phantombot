/**
 * Claude Code harness. Reference implementation for phantombot harnesses.
 *
 * Spawns `claude --print` and streams its stream-json stdout back as
 * HarnessChunks. Tool execution (Bash / Read / Write / WebFetch / etc.)
 * happens inside the claude subprocess — phantombot only sees the text
 * the model emits.
 *
 * Patches inherited from earlier work on a claude-max-api-proxy fork
 * (~/clawd/claude-proxy/ on the OpenClaw VPS):
 *
 *   1. PROMPT VIA STDIN, NOT ARGV.
 *      Linux ARG_MAX (~2 MB) is a real ceiling for large persona/memory
 *      contexts. argv-based prompts hit `spawn E2BIG`. claude --print
 *      reads stdin natively when no prompt arg is given.
 *
 *   2. SYSTEM PROMPT VIA --system-prompt.
 *      If you embed the persona inside the user-prompt body (e.g. wrapped
 *      in <system> tags), claude treats it as user-input data and often
 *      shortcuts to terse / sentinel responses. --system-prompt installs
 *      the persona as Claude Code's actual system prompt; it also drops
 *      Claude Code's per-machine dynamic sections (cwd, env, git status)
 *      which is what we want for a chat agent.
 *
 *   3. --permission-mode bypassPermissions.
 *      In --print mode there is no human to approve tool use. Without
 *      this, tool calls silently fail or hang. Acceptable trade-off for a
 *      single-operator chat agent on a trusted host. Re-evaluate if you
 *      ever multi-tenant.
 *
 *   4. --fallback-model sonnet.
 *      When opus rate-limits, claude transparently retries on sonnet
 *      within the SAME subprocess and SAME tool loop. Cleanest possible
 *      Anthropic-internal fallback. Configurable via env.
 *
 *   5. NO --bare.
 *      --bare strips Claude Code defaults (auto-memory, hook discovery,
 *      CLAUDE.md auto-load) but requires ANTHROPIC_API_KEY and refuses
 *      OAuth/keychain credentials. Incompatible with the Claude Max
 *      subscription path. Don't add it back unless that changes upstream.
 *
 * Auth model under phantombot:
 *   The entire ANTHROPIC_* / CLAUDE_CODE_* auth+routing namespace is
 *   filtered out of the subprocess env (see filterAuthEnv) so claude
 *   resolves credentials only from ~/.claude/.credentials.json (the OAuth
 *   path that backs Claude Max). Phantombot does not hold or pass any
 *   API keys, auth tokens, or base-URL overrides.
 */

import { access, constants } from "node:fs/promises";
import type {
  Harness,
  HarnessChunk,
  HarnessModelInfo,
  HarnessRequest,
} from "./types.ts";
import { buildToolCall } from "./toolNote.ts";
import { DEFAULT_REASONING_REPLAY, type ParseEventResult, type ReasoningReplayConfig } from "./reasoningReplay.ts";
import { withPersonaEnv } from "../lib/envBootstrap.ts";
import { agentSpawnEnv, harnessSpawnEnv } from "../lib/vault.ts";
import { claudeBodyGuardHookEntry } from "../lib/bodyPathGuard.ts";
import { phantombotSelfCommand } from "../lib/embeddedPi.ts";
import { ENV_SECURITY_SESSION } from "../security/session.ts";
import { SECURITY_MCP_SERVER, SECURITY_MCP_SUBCOMMAND } from "../security/mcpServer.ts";
import {
  type HarnessActivity,
  runHarnessProcess,
} from "../lib/harnessRunner.ts";
import { log } from "../lib/logger.ts";
import { spawnInNewSession } from "../lib/processGroup.ts";
import {
  argvNeedsTempFiles,
  createHarnessTempDir,
  type HarnessTempDir,
} from "../lib/harnessArgvFiles.ts";
import {
  buildForegroundMcpConfig,
  EMPTY_MCP_CONFIG,
} from "../mcp/harnessConfig.ts";
import { renderConversationPayload } from "./payload.ts";
import { adaptRequestForPbotTools } from "../persona/pbotPrompt.ts";

export interface ClaudeHarnessConfig {
  /** Path to the `claude` CLI binary. Default: "claude" (looked up in PATH). */
  bin: string;
  /** Model alias passed to --model. Typically "opus", "sonnet", or "haiku". */
  model: string;
  /** Model alias passed to --fallback-model. Empty string disables. */
  fallbackModel: string;
  /**
   * Narration-decay replay config (issue #551). Omitted = defaults
   * (DEFAULT_REASONING_REPLAY); tests pass short windows. Present = on.
   */
  reasoningReplay?: Partial<ReasoningReplayConfig>;
}

export class ClaudeHarness implements Harness {
  readonly id = "claude";
  /**
   * GHSA-w7w8: a sandboxed (untrusted) turn runs with claude's built-in tools
   * OFF and only the runtime's sandbox + broker served over MCP. The claude
   * process itself gets no vault secret (boundedClaudeEnv); the sandboxed
   * commands get the vault from the session (session.ts).
   */
  readonly supportsSecuritySession = true;

  constructor(
    private readonly config: ClaudeHarnessConfig,
    // Injectable so the Windows argv-length branch below is testable on a
    // POSIX CI runner. Prod callers pass only the config and get the real
    // platform.
    private readonly platform: NodeJS.Platform = process.platform,
  ) {}

  modelInfo(): HarnessModelInfo {
    return {
      model: this.config.model,
      fallbackModel: this.config.fallbackModel || undefined,
    };
  }

  async available(): Promise<boolean> {
    try {
      // Best-effort check — if the bin path is absolute, stat it; otherwise
      // assume PATH-resolution works and let invoke() surface a real error.
      if (this.config.bin.startsWith("/")) {
        await access(this.config.bin, constants.X_OK);
      }
      return true;
    } catch {
      return false;
    }
  }

  async *invoke(rawReq: HarnessRequest): AsyncGenerator<HarnessChunk> {
    // Foreground turns run --strict-mcp-config pointed at phantombot's OWN
    // proxy — the typed pbot_* tools plus the persona's registered servers
    // (#820) — so account-level claude.ai connectors never inject into a
    // phantombot prompt. Background/nightly (mcpMode "none") keep the
    // zero-server config. Best-effort: any failure resolves to the empty
    // config, so the isolation holds regardless.
    const bounded = rawReq.securitySession !== undefined;
    const foregroundMcpConfig = bounded
      ? securityMcpConfig(phantombotSelfCommand())
      : rawReq.mcpMode === "none"
        ? undefined
        : await buildForegroundMcpConfig(rawReq.persona, {
            conversation: rawReq.conversation,
            turnId: rawReq.turnId,
            trusted: rawReq.trusted,
          });
    // The prompt documents the CLI only for what this spawn has no tool for.
    const pbotTools = !bounded && foregroundMcpConfig !== undefined && foregroundMcpConfig !== EMPTY_MCP_CONFIG;
    const req: HarnessRequest = adaptRequestForPbotTools(rawReq, pbotTools);
    // Argv-length workaround. Claude's conversation payload already travels on
    // stdin, but the persona/memory system prompt still rides on argv via
    // `--system-prompt <text>`, and that one string can outgrow what execve
    // will take:
    //
    //   - Windows: megan's BOOT.md alone blows the ~8,191-char command-line
    //     limit and the child fails with "The command line is too long."
    //   - Linux: a single argv string is capped at 131,071 bytes
    //     (MAX_ARG_STRLEN), so a persona with a large journal dies at spawn
    //     with `E2BIG: argument list too long` (#426).
    //
    // Either way the answer is the same: spill the system prompt to a temp
    // file and pass `--system-prompt-file <file>` instead. Sizing on the
    // system prompt specifically is right because it IS the single argv
    // element at risk - every other arg here is a short flag or a bounded
    // JSON blob. See harnessArgvFiles.
    const systemPromptBytes = Buffer.byteLength(req.systemPrompt, "utf8");
    const useTempFiles = argvNeedsTempFiles(this.platform, systemPromptBytes);
    let temp: HarnessTempDir | undefined;
    let systemPromptFile: string | undefined;
    if (useTempFiles) {
      // The spill is a best-effort OPTIMISATION, never a precondition. It
      // touches the filesystem (mkdir + write under the persona's own tmp), and
      // a filesystem can say no: disk full, read-only mount, a persona dir
      // whose perms drifted. None of those are a reason to refuse the turn, and
      // on a headless box nobody is watching to fix it, so a throw here must
      // degrade to the inline argument rather than propagate.
      //
      // What the degraded path costs is honest and bounded: on Linux the inline
      // `--system-prompt` still spawns fine for anything under MAX_ARG_STRLEN,
      // so a prompt in the 96 KB-128 KB spill band simply works. Above it (or on
      // Windows, where the whole command line is the budget) the spawn fails
      // with E2BIG / "command line is too long" - which runWithFallback now
      // catches and rolls to the next harness. Worst case is a slower turn on a
      // fallback harness; never a dead daemon.
      try {
        temp = await createHarnessTempDir(req.tmpBaseDir);
        systemPromptFile = await temp.file("system-prompt.md", req.systemPrompt);
      } catch (err) {
        log.warn("claude.invoke could not spill the system prompt to a file; passing it inline", {
          tmpBaseDir: req.tmpBaseDir,
          systemPromptBytes,
          error: err instanceof Error ? err.message : String(err),
        });
        // mkdtemp may have succeeded and only the write failed - drop the dir
        // rather than leak it. cleanup() never throws.
        await temp?.cleanup();
        temp = undefined;
        systemPromptFile = undefined;
      }
    }
    try {


    const args = this.buildArgs(
      req.systemPrompt,
      bounded ? "none" : req.toolsMode,
      systemPromptFile,
      bounded ? undefined : req.mcpMode,
      foregroundMcpConfig,
      bounded,
    );
    log.debug("claude.invoke spawning", {
      bin: this.config.bin,
      argCount: args.length,
      tempFiles: useTempFiles,
      systemPromptBytes,
    });

    // The env this spawn starts from, with THIS persona's encrypted vault
    // applied — the ONLY runtime credential source since #452 (plaintext .env
    // is a one-way legacy import, never re-read). On the daemon that is
    // `process.env` reconciled in place (a `vault set` from the previous turn
    // becomes visible, another persona's keys are removed); inside an engine
    // scope it is a per-spawn copy and the application's env is never written
    // (see harnessSpawnEnv).
    // A sandboxed turn's claude process never loads the vault: it starts from
    // a fixed allowlist of the daemon's own non-secret env (GHSA-w7w8). The
    // session hands the vault to sandboxed commands only.
    // #820: on a normal turn, only the `[vault] agent_env` allow-list of vault
    // secrets (all of them when unset) reaches the agent.
    const spawnEnv = bounded
      ? boundedClaudeEnv(process.env)
      : await agentSpawnEnv(await harnessSpawnEnv(req.persona), req.persona);

    // OAuth-on-host: don't leak any ANTHROPIC_* / CLAUDE_CODE_* auth or
    // routing var into the subprocess env (the vault may have supplied one),
    // so claude resolves credentials from ~/.claude/.credentials.json.
    const env = withPersonaEnv(
      {
        ...filterAuthEnv(spawnEnv),
        // Background agents are disabled by product policy. This flag makes
        // the CLI strip `run_in_background` from the Bash and Task tool
        // SCHEMAS entirely (verified against claude 2.1.170), so the model
        // cannot background anything — the capability is never advertised.
        // It must be set HERE, after filterAuthEnv: the filter strips the
        // whole CLAUDE_CODE_* namespace from the inherited env, so exporting
        // it in ~/.env or the shell would silently NOT reach the subprocess
        // (and a stray CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=0 out there must
        // not be able to re-enable backgrounding).
        CLAUDE_CODE_DISABLE_BACKGROUND_TASKS: "1",
      },
      req.persona,
      req.conversation,
      req.turnId,
      req.scratchDir,
      req.trusted,
    );
    const envMap = env as Record<string, string>;
    delete envMap[ENV_SECURITY_SESSION];
    if (req.securitySession) envMap[ENV_SECURITY_SESSION] = JSON.stringify(req.securitySession);

    const proc = spawnInNewSession([this.config.bin, ...args], {
      // A sandboxed turn starts claude (and its __security_mcp child) from a
      // runtime-owned directory, never the workspace: a planted bunfig.toml
      // or .mcp.json there must not run on the host before confinement.
      cwd: req.securitySession
        ? process.platform === "win32"
          ? `${process.env.SystemRoot ?? "C:\\Windows"}\\System32`
          : "/"
        : req.workingDir,
      env,
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
    });

    // Everything below the spawn — stdin write, kill coordinator, stdout JSONL
    // pump, kill-cause / exit-code → terminal chunk — is the shared engine. The
    // per-CLI variable points are the parser (parseStreamJson), the idle-timer
    // activity classifier (claudeActivity), and the done meta.
    yield* runHarnessProcess({
      proc,
      req,
      harnessId: this.id,
      stdinPayload: renderStdinPayload(req),
      parseEvent: parseStreamJson,
      toolBoundary: claudeToolBoundaries,
      activity: claudeActivity,
      reasoningReplay: this.config.reasoningReplay ?? DEFAULT_REASONING_REPLAY,
      // Issue #598: claude's stream-json always ends with a `result` envelope
      // (mapped to the done marker in parseStreamJson). Narration is now
      // expected user-visible output mid-turn (#580/#587), so exit-code 0
      // alone can no longer distinguish "mid-turn" from "finished" — an
      // exit-0 run without the marker is a truncated stream that must fall
      // through to the next harness, not a succeeded narration-only turn.
      requireCompletion: true,
      // parseStreamJson maps only a SUCCESSFUL `result` envelope to `done`,
      // and there is exactly one per run.
      replyComplete: () => true,
      buildDoneMeta: () => ({
        harnessId: this.id,
        model: this.config.model,
      }),
    });

    } finally {
      // Remove the temp system-prompt file once the child has exited (or the
      // consumer stopped iterating early). No-op on POSIX.
      await temp?.cleanup();
    }
  }

  private buildArgs(
    systemPrompt: string,
    toolsMode?: "none" | { allow: string[] },
    // When set (Windows, or an oversized prompt on any platform), the persona
    // system prompt is passed by FILE (`--system-prompt-file`) instead of
    // inline (`--system-prompt <text>`) to stay under the argv length limit.
    systemPromptFile?: string,
    // `"none"` runs this turn with ZERO MCP servers — see the block below.
    mcpMode?: "none",
    // Foreground turns only: the `--mcp-config` payload pointing at phantombot's
    // own registry/proxy. Undefined on background turns (mcpMode "none").
    foregroundMcpConfig?: string,
    // Bounded turn (GHSA-w7w8): built-ins already off via toolsMode "none";
    // the settings deny them by name too, belt and braces.
    bounded = false,
  ): string[] {
    const args = [
      "--print",
      "--output-format", "stream-json",
      "--verbose",
      "--include-partial-messages",
      "--no-session-persistence",
      "--permission-mode", "bypassPermissions",
      "--model", this.config.model,
      // Pre-prompting trim (phantombot supplies persona / memory / scheduling
      // itself, so Claude Code's daily-driver scaffolding is pure noise here):
      //   --disallowedTools Workflow,Task
      //     Workflow: drops the Workflow tool from the available set. The
      //     "you typed 'workflow', use the Workflow tool" system nudge ONLY
      //     fires because that tool is loaded — removing the tool kills the
      //     nudge at source. (We deny by name rather than via the --settings
      //     deny-list because disallowedTools removes it from the advertised
      //     surface, which is what actually suppresses the injected reminder.)
      //     Task: removes the subagent tool entirely — foreground AND
      //     background. Subagents are disabled by product policy (the owner's
      //     standing rule is "no subagents, ever"); combined with
      //     CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1 in the env (strips
      //     run_in_background from the remaining tool schemas) and the
      //     subagent tripwire in parseStreamJson, background/side agents are
      //     structurally impossible rather than merely discouraged.
      //   --disable-slash-commands
      //     Suppresses the entire injected "available skills" block
      //     (deep-research / loop / schedule / verify / code-review / …).
      //   --exclude-dynamic-system-prompt-sections
      //     Explicitly drops the per-machine cwd/env/git cruft. --system-prompt
      //     already drops most of it; this is the canonical belt-and-suspenders.
      // NB: account-level claude.ai MCP connectors (Gmail / Calendar / Drive /
      // IBKR) are tools, not skills or Workflow, so --disallowedTools does not
      // touch them. Their isolation is handled separately by --strict-mcp-config
      // (see the MCP block below), which points claude at phantombot's OWN
      // registry so those connectors don't inject into a phantombot prompt while
      // staying available on Claude Desktop.
      "--disallowedTools", "Workflow,Task",
      "--disable-slash-commands",
      "--exclude-dynamic-system-prompt-sections",
    ];
    if (this.config.fallbackModel) {
      args.push("--fallback-model", this.config.fallbackModel);
    }
    // Tool-less threat-judge mode. Per `claude --help`, `--tools ""` (empty
    // string) disables the ENTIRE built-in tool surface — a positive
    // zero-tools grant, not an enumerated deny-list that rots as new tools
    // ship. This is what makes "read, don't act" structural: a bare
    // classifier completion has nothing to act with. (bypassPermissions above
    // is moot when there are no tools to permit — belt and suspenders.)
    if (toolsMode === "none") {
      args.push("--tools", "");
    } else if (toolsMode && toolsMode.allow.length > 0) {
      // Positive tool grant for background turns with a known job (#387).
      // `--tools "Bash,Edit,Read"` replaces the built-in set with exactly
      // these — same positive-grant shape as `--tools ""`, so it doesn't rot
      // as new tools ship. Nightly uses it to drop Glob/Grep: claude's native
      // search tools fan out across parallel workers and walk the tree from
      // cwd, which is what turned one confused stage into a barrage of macOS
      // TCC prompts. The stage has `phantombot memory search` (FTS +
      // semantic) and knows its own paths, so it never needed a tree walk.
      args.push("--tools", toolsMode.allow.join(","));
    }
    // MCP isolation — EVERY claude turn runs `--strict-mcp-config`, which tells
    // claude to use ONLY the servers in `--mcp-config` and ignore ~/.claude.json
    // AND the account-level claude.ai connectors bound to the Claude Max OAuth
    // login (IBKR / Gmail / Calendar / Drive). Two payloads:
    //
    //   - Background/nightly (mcpMode "none"): an EMPTY server map. Nightly needs
    //     no MCP, and an unauthenticated remote connector would otherwise block
    //     the `--print` init handshake on an OAuth flow that can never complete,
    //     so the stage emits nothing and is killed at the idle ceiling.
    //
    //   - Foreground persona turns: phantombot's OWN registry, projected via the
    //     loopback proxy (foregroundMcpConfig) — empty until the persona
    //     registers servers with `phantombot mcp add`. This is the #338 fix: the
    //     account connectors are wanted on Claude Desktop (account settings
    //     untouched) but must NOT inject their tool schemas + server
    //     instructions into every phantombot prompt, where they're noise and an
    //     untrusted-input surface. strict-mcp-config on foreground closes that.
    if (mcpMode === "none") {
      args.push("--strict-mcp-config", "--mcp-config", EMPTY_MCP_CONFIG);
    } else {
      args.push(
        "--strict-mcp-config",
        "--mcp-config",
        foregroundMcpConfig ?? EMPTY_MCP_CONFIG,
      );
    }
    // Per-invocation settings injection. Layers additively on top of the user's
    // own ~/.claude/settings.json — we don't touch that file, so an operator
    // running `claude` directly on this host (e.g. for emergency repairs) is
    // unaffected. See PHANTOMBOT_INJECTED_CLAUDE_SETTINGS for the policy.
    //
    // EVERY turn gets the body-path guard (#718): a Bash-only PreToolUse
    // hook that refuses a `gh` call about to publish a literal `@/path` body.
    args.push(
      "--settings",
      JSON.stringify(
        bounded
          ? claudeBoundedSettings()
          : claudeTurnSettings(phantombotSelfCommand()),
      ),
    );
    if (systemPromptFile) {
      // Read the persona system prompt from a file to keep it off the
      // length-limited command line. Verified against Claude Code.
      args.push("--system-prompt-file", systemPromptFile);
    } else {
      args.push("--system-prompt", systemPrompt);
    }
    return args;
  }
}

/** Claude's built-in tools, denied by name in a bounded turn. */
export const CLAUDE_BUILTIN_TOOLS = [
  "Bash", "Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "Glob", "Grep",
  "LS", "WebFetch", "WebSearch", "Task", "Workflow", "TodoWrite",
] as const;

/** --settings for a bounded turn: only the two session MCP tools may run. */
export function claudeBoundedSettings(): Record<string, unknown> {
  return {
    permissions: {
      deny: [...PHANTOMBOT_INJECTED_CLAUDE_SETTINGS.permissions.deny, ...CLAUDE_BUILTIN_TOOLS],
      allow: [`mcp__${SECURITY_MCP_SERVER}__sandbox`, `mcp__${SECURITY_MCP_SERVER}__broker`],
    },
    enableAllProjectMcpServers: false,
  };
}

/**
 * The --mcp-config of a bounded turn: ONE stdio server, this phantombot's
 * `__security_mcp`. The session token is not in argv; the server reads it
 * from the env claude hands it.
 */
export function securityMcpConfig(self: string[]): string {
  return JSON.stringify({
    mcpServers: {
      [SECURITY_MCP_SERVER]: {
        type: "stdio",
        command: self[0],
        args: [...self.slice(1), SECURITY_MCP_SUBCOMMAND],
      },
    },
  });
}

/**
 * Non-secret env a bounded claude turn may inherit: enough to find the binary,
 * its own OAuth login under HOME, locale and an HTTP proxy. Nothing from the
 * vault — this is built from a fixed allowlist, never by stripping known keys.
 */
const BOUNDED_ENV_ALLOW = new Set([
  "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM", "TMPDIR", "TZ",
  "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR",
  "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
  "SystemRoot", "SYSTEMROOT", "windir", "ComSpec", "PATHEXT", "USERPROFILE",
  "APPDATA", "LOCALAPPDATA", "TEMP", "TMP", "HOMEDRIVE", "HOMEPATH",
]);
export function boundedClaudeEnv(source: NodeJS.ProcessEnv): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(source)) {
    if (v === undefined) continue;
    if (BOUNDED_ENV_ALLOW.has(k) || k.startsWith("LC_")) out[k] = v;
  }
  return out;
}

/**
 * The per-invocation --settings object: the injected policy and the body-path
 * guard on every turn (#718).
 */
export function claudeTurnSettings(self: string[]): Record<string, unknown> {
  return {
    ...PHANTOMBOT_INJECTED_CLAUDE_SETTINGS,
    hooks: { PreToolUse: [claudeBodyGuardHookEntry(self)] },
  };
}

/**
 * Settings injected into every `claude --print` invocation via `--settings`.
 *
 * The Claude Code harness ships a small set of "deferred" tools the model can
 * call from inside a session — including `CronCreate` / `CronDelete` /
 * `CronList`, an in-memory single-session scheduler. They're session-bound:
 * dies with the subprocess, invisible to `phantombot task list`, no audit
 * trail, no persistence across phantombot restarts.
 *
 * That makes them a foot-gun for our use case. A persona ("matt") asked for a
 * recurring check called CronCreate — the schedule lived ~5 seconds (until
 * the --print subprocess exited) and the user had no way to verify. The
 * positive fix is the SCHEDULING_TOOLS_SECTION in persona/builder.ts which
 * teaches the model to use `phantombot task` instead. THIS deny-list is the
 * backstop: even if the model reaches for CronCreate in a moment of weakness,
 * the harness refuses.
 *
 * We deliberately deny only the three scheduler tools. Bash, Read, Edit,
 * WebFetch, and the rest of the Claude Code surface remain available — we're
 * not crippling the harness, just removing the one footgun that has zero
 * legitimate use given `phantombot task` exists.
 *
 * ─────────────────────────────────────────────────────────────────────────
 * FRAME THIS CORRECTLY: the FEATURE is `phantombot task`, not the deny-list.
 *
 * Denying Cron* is not phantombot lacking a scheduler — it is phantombot
 * REPLACING a deliberately-inferior one with a better one. `phantombot task`
 * is a real, persistent scheduler: SQLite-backed, survives restarts and
 * crashes, visible in `phantombot task list`, every fire logged to
 * `task_runs`, cancelable by id, with two-layer delivery guarantees. The
 * harness's Cron* tools are the opposite on every axis — session-bound,
 * vanish when the --print subprocess exits seconds later, invisible to the
 * user, no fire log, no persistence. They LOOK like they work and silently
 * don't.
 *
 * So this is a phantombot capability that goes above and beyond the harness
 * default, not a hole in it. Do NOT "restore functionality" by removing this
 * deny-list — that re-opens the exact silent-failure footgun (`phantombot
 * task` already covers every legitimate use). Intentional, load-bearing.
 * ─────────────────────────────────────────────────────────────────────────
 *
 * Layering: --settings is additive on top of ~/.claude/settings.json. The
 * operator's own user settings are NOT modified by phantombot, so running
 * `claude` directly outside phantombot (emergency repairs, dev work) is
 * unaffected by this injection.
 *
 * Exported for testing and so the doc-string above is greppable.
 */
export const PHANTOMBOT_INJECTED_CLAUDE_SETTINGS = {
  permissions: {
    deny: [
      "CronCreate",
      "CronDelete",
      "CronList",
    ],
  },
} as const;

/**
 * Prefixes whose entire namespace is treated as authentication/routing
 * config for the claude subprocess. Anything matching one of these is
 * dropped from the inherited env UNLESS it is explicitly allow-listed in
 * AUTH_ENV_ALLOW below.
 *
 * Denylisting individual names (the old behaviour, which only stripped
 * ANTHROPIC_API_KEY) is fragile: ANTHROPIC_AUTH_TOKEN, ANTHROPIC_BASE_URL,
 * CLAUDE_CODE_OAUTH_TOKEN, CLAUDE_CODE_USE_BEDROCK, etc. all silently flip
 * claude off the Max-subscription OAuth path. The active persona's vault is
 * applied to the spawn env right before this runs, so a stray
 * `phantombot vault set ANTHROPIC_AUTH_TOKEN …` would leak straight through.
 * Allow-listing the namespace closes the whole family at once.
 */
const AUTH_ENV_PREFIXES = ["ANTHROPIC_", "CLAUDE_CODE_"] as const;

/**
 * Known-safe vars inside the auth namespace that may still pass through to
 * the subprocess. Empty today — the codebase reads none of these itself,
 * and the claude subprocess must take its credentials only from
 * ~/.claude/.credentials.json. Add a name here only with a clear reason.
 */
const AUTH_ENV_ALLOW = new Set<string>([]);

/**
 * Strip the entire ANTHROPIC_* / CLAUDE_CODE_* auth+routing namespace from
 * the inherited env so the subprocess uses OAuth credentials at
 * ~/.claude/.credentials.json. Exported for testing.
 */
export function filterAuthEnv(
  source: NodeJS.ProcessEnv,
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(source)) {
    if (v === undefined) continue;
    const inAuthNamespace = AUTH_ENV_PREFIXES.some((p) => k.startsWith(p));
    if (inAuthNamespace && !AUTH_ENV_ALLOW.has(k)) continue;
    out[k] = v;
  }
  return out;
}

/**
 * Build the stdin payload. Format: history rendered as alternating
 * blocks, then the new user message at the end. Claude Code reads this
 * as the (single) user-side input in --print mode.
 *
 * Exported for testing.
 */
export function renderStdinPayload(req: HarnessRequest): string {
  return guardLeadingSlash(renderConversationPayload(req));
}

/**
 * Line prepended when the payload would otherwise start with "/" (#801).
 * Plain prose, never a "/word", so it can't itself trip the CLI.
 */
export const LEADING_SLASH_GUARD =
  '(Conversation text follows. A leading "/" in it is message text, not a command.)';

/**
 * Claude Code reads stdin that STARTS with "/word" as a slash command. With
 * --disable-slash-commands it then prints "/word isn't available in this
 * environment." and exits WITHOUT calling the model (#801). History is replayed
 * verbatim at the top of the payload, so any stored user turn that starts with
 * "/" (a group "/reset", a pasted path like "/Users/...") breaks every turn
 * while it is the oldest one in the window. The same goes for a current
 * message with no history in front of it.
 *
 * Only a payload that would start with "/" is changed, so every other payload
 * (and its prompt-cache prefix) is byte-identical to before. Leading whitespace
 * is ignored when checking, in case a future CLI trims stdin first.
 *
 * Exported for testing.
 */
export function guardLeadingSlash(payload: string): string {
  if (!payload.trimStart().startsWith("/")) return payload;
  return `${LEADING_SLASH_GUARD}\n\n${payload}`;
}

/**
 * Translate one stream-json line into a HarnessChunk. Returns undefined for
 * lines we want to ignore.
 *
 * Claude's stream-json schema is documented in the Claude Code docs but
 * informally: each line has a `type` (system / user / assistant / result)
 * and a `message` payload. The assistant content is an array of blocks
 * with their own `type`: `text`, `thinking`, `tool_use`, `tool_result`.
 * Claude reports tool results in user-typed messages; we surface those as
 * heartbeats too so the timeout coordinator can clear the tool-running latch
 * without flushing user-visible narration.
 *
 * Channel layers want three distinct signals from us:
 *   - `text` blocks → user-visible reply (concatenate, surface verbatim).
 *   - `tool_use` blocks → `progress` so the channel layer can flush pending
 *     narration before the model runs its tool.
 *   - `thinking` / `tool_result` → `heartbeat` (refreshes typing indicator,
 *     but does NOT flush narration — mirrors pi.ts behavior).
 *
 *   - `thinking` / `tool_result` → `heartbeat` (refreshes typing indicator,
 *     but does NOT flush narration — mirrors pi.ts behavior).
 *
 * If a single assistant message contains BOTH text and non-text blocks,
 * text wins (it carries strictly more signal). If it has both tool_use
 * and thinking, progress wins (tool_use is the signal that matters).
 * Thinking-only messages get a heartbeat — they don't fragment the
 * narration bubble.
 *
 * Reasoning content is never streamed as reply text. It IS captured (from
 * `stream_event` thinking_delta fragments) into the narration-decay replay
 * buffer (issue #551), where the engine's quiet window may surface the
 * newest un-emitted slice as a `replay` row — model-written text only,
 * user-channel-only, never persisted. `redacted_thinking` blocks (complete
 * envelopes and content_block_start events) carry no readable text but ARM
 * the replay fallback chain.
 *
 * Exported for testing.
 */
/**
 * API-error statuses the claude CLI can stamp on an assistant message.
 * Taken from the CLI's own schema (v2.1.206):
 *
 *   authentication_failed · oauth_org_not_allowed · billing_error ·
 *   rate_limit · overloaded · invalid_request · model_not_found ·
 *   server_error · unknown · max_output_tokens
 *
 * When the account's 5-hour session (or weekly) cap is spent, the CLI wraps
 * its "You've hit your session limit · resets 1:40pm" notice as an ORDINARY
 * assistant text block and stamps the envelope with `error: "rate_limit"` and
 * `is_api_error_message: true`. The text is indistinguishable from a real
 * reply; the `error` field is not. We gate on the field.
 *
 * `max_output_tokens` is deliberately NOT treated as a synthetic error: it
 * means the model produced a genuine (if truncated) reply that hit the output
 * cap. Dropping it would discard real assistant output. Every other status is
 * a synthetic CLI-authored message that must never reach the user.
 *
 * Anything else non-empty is also treated as an error — an unknown future
 * status is far likelier to be a new synthetic error than a real reply, and
 * this direction fails SAFE: we fall through to the next harness, which
 * answers the turn. (The opposite default would stream CLI error prose to the
 * user as if it were the phantom talking.)
 */
const NON_ERROR_API_STATUSES = new Set(["max_output_tokens"]);

/**
 * Does this stream-json envelope carry subagent lineage? Three markers,
 * all verified against claude 2.1.170:
 *   - `subagent_type` on the envelope — stamped on messages belonging to a
 *     Task-spawned subagent.
 *   - `isSidechain: true` — the CLI's own sidechain (subagent) flag.
 *   - a `tool_use` block named `Task` — the spawn call itself.
 * Exported for testing.
 */
export function isSubagentActivity(obj: Record<string, unknown>): boolean {
  if (typeof obj.subagent_type === "string" && obj.subagent_type.length > 0) {
    return true;
  }
  if (obj.isSidechain === true) return true;
  const message = obj.message as Record<string, unknown> | undefined;
  const content = message?.content;
  if (Array.isArray(content)) {
    for (const part of content) {
      if (typeof part !== "object" || part === null) continue;
      const p = part as Record<string, unknown>;
      if (p.type === "tool_use" && p.name === "Task") return true;
    }
  }
  return false;
}

/**
 * The API-error status stamped on a stream-json envelope, if any.
 *
 * NOTE: this is exit-code independent, and that matters. Observed on the wire
 * with a forced `model_not_found`, the CLI emitted the error message and then
 * exited **0** with `{"subtype":"success","is_error":true}`. The orchestrator's
 * fall-through only triggers on a non-zero exit OR a recoverable error chunk —
 * so gating on the exit code alone would stream the CLI's error text to the
 * user as the phantom's answer and never fail over. Emitting a recoverable
 * error chunk the moment we see this field fixes both.
 *
 * Exported for testing.
 */
export function apiErrorStatus(obj: Record<string, unknown>): string | undefined {
  const err = obj.error;
  if (typeof err !== "string") return undefined;
  const status = err.trim();
  if (status.length === 0) return undefined;
  if (NON_ERROR_API_STATUSES.has(status)) return undefined;
  return status;
}

export function parseStreamJson(parsed: unknown): ParseEventResult {
  if (typeof parsed !== "object" || parsed === null) return undefined;
  const obj = parsed as Record<string, unknown>;

  // Subagent tripwire. Background agents and the Task tool are disabled by
  // policy (CLAUDE_CODE_DISABLE_BACKGROUND_TASKS in the env + Task in
  // --disallowedTools), so the CLI should never emit subagent activity. If a
  // future CLI version routes around those guards, any envelope carrying
  // subagent lineage becomes a RECOVERABLE, TERMINAL error: the runner kills
  // the subprocess immediately and suppresses every line after this one, and
  // the orchestrator falls through to the next harness instead of letting an
  // unmonitored agent run loose. Fail-safe direction, same as the API-error
  // gate below.
  if (isSubagentActivity(obj)) {
    return {
      type: "error",
      error: "claude emitted subagent activity (disabled by phantombot policy)",
      recoverable: true,
      terminal: true,
    };
  }

  // Completion marker (issue #598). The CLI's stream-json always ends with a
  // `result` envelope — the "the model finished this turn" signal. Map it to
  // the engine's done marker so `requireCompletion` can tell a finished turn
  // from a stream that died mid-turn (narration + tool call, then the CLI
  // truncates and still exits 0): the gate turns that state into a recoverable
  // error instead of a succeeded turn with narration-only text. An `is_error`
  // result envelope (observed on the wire alongside exit 0, see the
  // apiErrorStatus note) is a failure, never a completion.
  if (obj.type === "result") {
    // Same classification as assistant envelopes: a `max_output_tokens` stop
    // is a real (truncated) reply, not a failure — every other stamped error
    // status is. The CLI has been observed exiting 0 alongside
    // is_error:true (see the apiErrorStatus wire note), so the flag — not the
    // exit code — decides.
    const status =
      typeof obj.error === "string" ? apiErrorStatus(obj) : undefined;
    if (status !== undefined) {
      return {
        type: "error",
        error: `claude api error: ${status}`,
        recoverable: true,
      };
    }
    if (obj.is_error === true) {
      return {
        type: "error",
        error: `claude result envelope reported an error (${typeof obj.subtype === "string" ? obj.subtype : "unknown subtype"})`,
        recoverable: true,
      };
    }
    return { type: "done", finalText: "", meta: undefined };
  }

  // API-error gate. Checked BEFORE content, and before the `message`/`content`
  // shape guards, so not one byte of a CLI-authored error message can stream to
  // the user. A synthetic error message looks exactly like a real assistant
  // reply (`model: "<synthetic>"`, a plain text block) — the only reliable
  // discriminator is the envelope's `error` field. Converting it to a
  // RECOVERABLE error here makes the orchestrator fall through to the next
  // harness silently: pi answers the turn, and the user never learns claude was
  // capped, overloaded, or misconfigured.
  if (obj.type === "assistant") {
    const status = apiErrorStatus(obj);
    if (status) {
      return {
        type: "error",
        error: `claude api error: ${status}`,
        recoverable: true,
        // Issue #559: a rate_limit envelope is the CLI giving up on the
        // upstream (or announcing the session cap). Whatever retry budget
        // remains INSIDE the claude subprocess — further backoff rounds,
        // the --fallback-model opus→sonnet cascade — would only burn
        // minutes against a provider that is not accepting work. Marking
        // the chunk terminal makes the runner kill the subprocess now and
        // suppress any further output, so the orchestrator advances to the
        // next harness within seconds. Same fail-safe shape as the subagent
        // tripwire: recoverable is unchanged, so fall-through is identical.
        ...(status === "rate_limit" ? { terminal: true as const } : {}),
      };
    }
  }

  const message = obj.message as Record<string, unknown> | undefined;
  if (!message) {
    // Reasoning capture (issue #551). With --include-partial-messages the CLI
    // streams raw Anthropic SSE events wrapped in `stream_event` envelopes;
    // thinking_delta fragments carry the model's chain-of-thought. Capture
    // the text into the shared replay buffer (the engine's narration-decay
    // quiet window decides if/when the user sees it) and emit a payload-less
    // heartbeat exactly like a complete thinking block — the signal is "the
    // model is alive", never a leak of chain-of-thought into the reply.
    if (obj.type === "stream_event") {
      const event = obj.event as Record<string, unknown> | undefined;
      const delta =
        typeof event === "object" && event !== null
          ? (event.delta as Record<string, unknown> | undefined)
          : undefined;
      if (
        typeof event === "object" &&
        event !== null &&
        event.type === "content_block_delta" &&
        typeof delta === "object" &&
        delta !== null &&
        delta.type === "thinking_delta" &&
        typeof delta.thinking === "string"
      ) {
        return delta.thinking.trim()
          ? { reasoning: delta.thinking, chunk: { type: "heartbeat" } }
          : { type: "heartbeat" };
      }
      // Text deltas arrive via the same envelopes; text surfaces from the
      // complete `assistant` envelopes below, so raw deltas stay ignored.
      // A redacted_thinking block ALSO announces itself here (content_block_start):
      // reasoning exists but is encrypted — arm the fallback chain (issue #551).
      if (
        typeof event === "object" &&
        event !== null &&
        event.type === "content_block_start" &&
        typeof event.content_block === "object" &&
        event.content_block !== null &&
        (event.content_block as Record<string, unknown>).type ===
          "redacted_thinking"
      ) {
        return { redacted: true, chunk: { type: "heartbeat" } };
      }
      return undefined;
    }
    return undefined;
  }
  const content = message.content;
  if (!Array.isArray(content)) return undefined;

  if (obj.type !== "assistant") {
    return content.some((part) => {
      if (typeof part !== "object" || part === null) return false;
      return (part as Record<string, unknown>).type === "tool_result";
    })
      ? { type: "heartbeat" }
      : undefined;
  }

  let text = "";
  let toolName: string | undefined;
  let toolInput: unknown;
  let sawOtherNonText = false;
  let sawRedactedThinking = false;
  for (const part of content) {
    if (typeof part === "object" && part !== null) {
      const p = part as Record<string, unknown>;
      if (p.type === "text" && typeof p.text === "string") {
        text += p.text;
      } else if (p.type === "tool_use") {
        toolName = typeof p.name === "string" ? p.name : toolName ?? "tool";
        toolInput = p.input;
      } else if (p.type === "redacted_thinking") {
        // Encrypted reasoning: nothing readable to capture, but its presence
        // arms the narration/tool-note fallback (issue #551).
        sawRedactedThinking = true;
      } else if (typeof p.type === "string") {
        sawOtherNonText = true;
      }
    }
  }
  if (text) return { type: "text", text };
  if (toolName) {
    const tool = buildToolCall(toolName, toolInput);
    return { type: "progress", note: tool.title, tool };
  }
  if (sawRedactedThinking) return { redacted: true, chunk: { type: "heartbeat" } };
  if (sawOtherNonText) return { type: "heartbeat" };
  return undefined;
}

export function claudeToolBoundaries(parsed: unknown) {
  // Claude's stream_event deltas do not provide a stable tool lifecycle pair.
  // The complete assistant message (including tool_use.id) is emitted before
  // execution begins; the matching complete user message carries tool_result.
  if (typeof parsed !== "object" || parsed === null) return undefined;
  const message = (parsed as Record<string, unknown>).message;
  if (typeof message !== "object" || message === null) return undefined;
  const content = (message as Record<string, unknown>).content;
  if (!Array.isArray(content)) return undefined;
  const boundaries: Array<{ phase: "start" | "end"; id: string }> = [];
  for (const part of content) {
    if (typeof part !== "object" || part === null) continue;
    const p = part as Record<string, unknown>;
    if (p.type === "tool_use" && typeof p.id === "string") {
      boundaries.push({ phase: "start", id: p.id });
    } else if (p.type === "tool_result" && typeof p.tool_use_id === "string") {
      boundaries.push({ phase: "end", id: p.tool_use_id });
    }
  }
  return boundaries.length > 0 ? boundaries : undefined;
}

function claudeActivity(
  parsed: unknown,
  chunk: HarnessChunk,
): HarnessActivity {
  if (chunk.type === "text" || chunk.type === "done") return "productive";
  if (typeof parsed !== "object" || parsed === null) {
    return chunk.type === "heartbeat" ? "model" : "productive";
  }
  const obj = parsed as Record<string, unknown>;
  // Reasoning is PROGRESS, not just liveness (2026-11-03, mirrors pi/codex).
  // With --include-partial-messages a thinking_delta arrives as a raw
  // `stream_event` envelope with no `message`, so the content loop below never
  // sees it; a non-empty delta here re-arms the full idle window instead of
  // only buying the thinking budget. The chunk stays a payload-less heartbeat.
  if (obj.type === "stream_event") {
    const event = obj.event;
    const delta =
      typeof event === "object" && event !== null
        ? (event as Record<string, unknown>).delta
        : undefined;
    if (
      typeof delta === "object" && delta !== null &&
      (delta as Record<string, unknown>).type === "thinking_delta" &&
      typeof (delta as Record<string, unknown>).thinking === "string" &&
      ((delta as Record<string, unknown>).thinking as string).trim().length > 0
    ) {
      return "productive";
    }
  }
  const message = obj.message as Record<string, unknown> | undefined;
  const content = message?.content;
  if (Array.isArray(content)) {
    let hasToolUse = false;
    let hasToolResult = false;
    for (const part of content) {
      if (typeof part !== "object" || part === null) continue;
      const type = (part as Record<string, unknown>).type;
      hasToolUse ||= type === "tool_use";
      hasToolResult ||= type === "tool_result";
    }
    if (hasToolUse) return "tool";
    if (hasToolResult) return "productive";
  }
  return chunk.type === "heartbeat" ? "model" : "productive";
}

// ---- Note for the next maintainer ----
// If you're tempted to add a tool-call passthrough here (translating Claude's
// internal tool_use events into something phantombot can act on), STOP. The
// whole architectural premise of phantombot is "let the harness do tools."
// If you build a tool layer here, you're rebuilding OpenClaw. Use the
// orchestrator's harness fallback chain instead, or extend the persona with
// instructions for the harness to do whatever the new feature needs.
