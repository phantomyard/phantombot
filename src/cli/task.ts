import { forwardToSandboxSession } from "../security/sandboxCli.ts";
/**
 * `phantombot task` — CRUD for scheduled tasks. Primarily for the
 * harnessed agent (called via Bash from inside a Claude session); a
 * `phantombot tasks` Clack TUI exists for human use but isn't expected
 * to be the main path.
 *
 * Tasks are persona-scoped. `add`, `list` and `selftest` target the current
 * persona — an explicit `--persona <name>` wins, then the harness-injected
 * PHANTOMBOT_PERSONA, then the host default (phantombot#439, phantombot#469).
 * With several personas autostarted in one process, "the current persona" is no
 * longer a single answer, and a task filed against the wrong persona simply
 * never fires because tick runs each persona's own queue.
 *
 * One-off vs recurring:
 *   - One-off (default): --in 10m or --at "2026-05-07 09:00"
 *   - Recurring: --every 1h (optionally --until <date> / --count <N> / --for <dur>)
 *   - Recurring WITHOUT an expiry runs forever. The agent is asked at every
 *     fire whether the task is still useful and is expected to cancel it
 *     (`phantombot task cancel <id>`) when not — see the hygiene footer in
 *     src/cli/tick.ts. Expiries remain available for tasks with a known
 *     end (e.g. "ping me every hour for the next 8 hours").
 *
 * Command-backed tasks:
 *   - Add --command "<shell command>" when the fire should run a local
 *     script directly instead of waking an LLM harness.
 *   - The positional prompt is still required and kept as audit context,
 *     but tick executes the command and logs stdout/stderr/exit status.
 *   - Commands receive a minimal environment by default. Use
 *     --secret NAME to expose specific env vars to the command.
 *   - This is for cheap pollers and integrations (Jira, Linear, mail,
 *     monitoring, local scripts) that wake the agent or call
 *     `phantombot notify` only when there is genuinely something to
 *     surface.
 */

import { defineCommand } from "citty";
import { groupConversation } from "../channels/phantomchat/groupPost.ts";

import { existsSync } from "node:fs";
import {
  type Config,
  loadConfig,
  personaDir,
  resolvePersona,
} from "../config.ts";
import type { WriteSink } from "../lib/io.ts";
import { log } from "../lib/logger.ts";
import {
  formatLocal,
  parseAt,
  parseDuration,
  parseEvery,
  parseFor,
  MAX_RECURRING_DURATION_MS,
} from "../lib/scheduleParser.ts";
import { openTaskStore, type Task, type TaskStore, type TaskRunRow } from "../lib/tasks.ts";
import { writeJournalEntry } from "../memory/journalIngest.ts";

export interface RunTaskAddInput {
  schedule?: string;
  prompt: string;
  description: string;
  /** --in 10m — relative one-off */
  relIn?: string;
  /** --at ISO — absolute one-off */
  absAt?: string;
  /** --every 1h — recurring interval */
  every?: string;
  /** --until ISO — recurring expiry (absolute) */
  until?: string;
  /** --count N — recurring expiry (count) */
  count?: number;
  /** --for 30d — recurring expiry (relative) */
  relFor?: string;
  /**
   * @deprecated `--silent` is a no-op as of the quiet-by-default fix.
   * Tick never auto-posts the harness reply to Telegram anymore; the
   * agent decides whether to call `phantombot notify` from inside the
   * prompt. Accepted for back-compat (with a stderr warning) until a
   * follow-up PR drops the flag and the DB column.
   */
  silent?: boolean;
  /** --force-long-running — allow recurring > 90d */
  forceLongRunning?: boolean;
  /** --command — run a shell command directly instead of waking a harness. */
  command?: string;
  /** --secret NAME — env var names to expose to a command task. */
  commandSecrets?: string[];
  /** --persona NAME — file the task against this persona. Default: PHANTOMBOT_PERSONA / host default. */
  persona?: string;
  /**
   * --trusted — the wake runs as a TRUSTED turn: no threat judge, no
   * sandbox, full host access. Agent tasks only; refused unless the caller is
   * a trusted turn or the owner's own shell (see trustedAddRefusal).
   */
  trusted?: boolean;
  /**
   * --group <id|conversation> — bind this task to a PhantomChat group: every
   * fire posts its final text there (see Task.deliverTo). Gated like
   * --trusted: an untrusted turn must not open a channel out to a group.
   */
  group?: string;
  /** --replace — cancel an active task already bound to the same group. */
  replace?: boolean;
  /** Env the trust check reads. Default: process.env (test seam). */
  env?: NodeJS.ProcessEnv;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

/** Set by tick in a command task's env, so a poller can never mint a trusted task. */
export const COMMAND_TASK_ENV_VAR = "PHANTOMBOT_COMMAND_TASK";

/**
 * Why `--trusted` is refused for this caller, or undefined when allowed.
 *
 * A trusted task skips the judge and the sandbox at every fire, so the flag
 * must come from the owner's authority, never from content: allowed from a
 * trusted turn (PHANTOMBOT_TRUSTED=1, which the orchestrator sets only for
 * principal/team turns and a trusted task's own wake) or from a shell with no
 * turn context at all (the owner at a terminal). Refused inside a sandbox
 * session, an untrusted turn, and a command task — a poller turning an email
 * into a trusted task is exactly the injection path this closes.
 */
export function trustedAddRefusal(env: NodeJS.ProcessEnv, command: string | undefined): string | undefined {
  if (command !== undefined) {
    return "--trusted applies to agent tasks only; a command task already runs on the host.";
  }
  if (env.PHANTOMBOT_SECURITY_SESSION !== undefined) {
    return "--trusted refused: this is a sandboxed turn.";
  }
  if (env[COMMAND_TASK_ENV_VAR] !== undefined) {
    return "--trusted refused: a command task cannot create trusted tasks.";
  }
  const inTurn = Boolean(env.PHANTOMBOT_TURN_ID?.trim() || env.PHANTOMBOT_CONVERSATION?.trim());
  if (inTurn && env.PHANTOMBOT_TRUSTED !== "1") {
    return "--trusted refused: only a trusted turn or the owner's own shell can create a trusted task.";
  }
  return undefined;
}

/**
 * Why `--group` is refused for this caller, or undefined when allowed.
 *
 * A group-bound task posts into a group on every fire, so binding one opens a
 * way out of the machine: content from an untrusted turn (an email, a webhook)
 * must not be able to point it. Same authority as `--trusted` — a trusted turn
 * or the owner's own shell.
 */
export function groupAddRefusal(
  env: NodeJS.ProcessEnv, command: string | undefined,
): string | undefined {
  if (command !== undefined) {
    return "--group applies to agent tasks only; a command task's fire posts nothing into a group.";
  }
  if (env.PHANTOMBOT_SECURITY_SESSION !== undefined) {
    return "--group refused: this is a sandboxed turn.";
  }
  if (env[COMMAND_TASK_ENV_VAR] !== undefined) {
    return "--group refused: a command task cannot bind a group delivery.";
  }
  const inTurn = Boolean(env.PHANTOMBOT_TURN_ID?.trim() || env.PHANTOMBOT_CONVERSATION?.trim());
  if (inTurn && env.PHANTOMBOT_TRUSTED !== "1") {
    return "--group refused: only a trusted turn or the owner's own shell can bind a task to a group.";
  }
  return undefined;
}

/**
 * Resolve the persona a task command targets.
 *
 * An explicit `--persona` must EXIST on disk. Filing against a typo'd name
 * would otherwise succeed silently and produce a task that can never fire —
 * no persona runs that queue — which is the worst possible outcome for a
 * scheduler: the user believes a reminder is set.
 *
 * Since #632 the RESOLVED persona is validated too, not just an explicit
 * one: a broken default (or env) persona used to fall through unchecked and
 * stamp every no-flag `task add` with a name whose dir does not exist — the
 * robbie host accumulated 23 never-firing tasks that way, one error line
 * per minute for 34 days. Used by the row-CREATING commands (add, selftest);
 * list/show/cancel/log deliberately skip the check so an orphaned queue
 * stays inspectable and cleanable.
 */
function resolveTaskPersona(
  config: Config,
  requested: string | undefined,
  err: WriteSink,
  /** Row-creating commands refuse a persona with no dir; readers do not. */
  opts: { requireDir?: boolean } = {},
): string | undefined {
  const persona = requested
    ? (() => {
        const dir = personaDir(config, requested);
        if (!existsSync(dir)) {
          err.write(`no persona '${requested}' at ${dir}\n`);
          return undefined;
        }
        return requested;
      })()
    : resolvePersona(requested, config);
  if (persona === undefined) return undefined;
  if (opts.requireDir) {
    const dir = personaDir(config, persona);
    if (!existsSync(dir)) {
      err.write(
        `default persona '${persona}' does not exist at ${dir} — pass --persona or run 'phantombot persona switch'\n`,
      );
      return undefined;
    }
  }
  return persona;
}

export async function runTaskAdd(input: RunTaskAddInput): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const persona = resolveTaskPersona(config, input.persona, err, { requireDir: true });
  if (!persona) return 2;
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const now = new Date();

    // `--silent` is now a no-op (see RunTaskAddInput JSDoc). Warn loudly
    // so the agent / caller stops scheduling around it before it goes
    // away entirely.
    if (input.silent) {
      err.write(
        "warning: --silent is deprecated and now a no-op. " +
        "Scheduled task fires are silent by default; call " +
        "`phantombot notify` from inside the task prompt if you " +
        "want the user notified.\n",
      );
    }

    if (input.command !== undefined && input.command.trim() === "") {
      err.write("--command cannot be empty.\n");
      return 2;
    }
    if (input.trusted === true) {
      const refusal = trustedAddRefusal(input.env ?? process.env, input.command);
      if (refusal) {
        err.write(`${refusal}\n`);
        return 2;
      }
    }
    let deliverTo: string | undefined;
    if (input.group !== undefined) {
      const refusal = groupAddRefusal(input.env ?? process.env, input.command);
      if (refusal) {
        err.write(`${refusal}\n`);
        return 2;
      }
      deliverTo = groupConversation(input.group);
      if (!deliverTo) {
        err.write(`--group: not a PhantomChat group: ${input.group}\n`);
        return 2;
      }
    }
    const commandSecrets = normalizeSecrets(input.commandSecrets ?? []);
    if (commandSecrets.length > 0 && input.command === undefined) {
      err.write("--secret requires --command.\n");
      return 2;
    }
    for (const name of commandSecrets) {
      if (!isEnvName(name)) {
        err.write(`invalid --secret name: ${name}\n`);
        return 2;
      }
    }

    // Determine mode: one-off or recurring.
    const isRecurring = Boolean(input.every);
    const isOneOff = Boolean(input.relIn) || Boolean(input.absAt) || (!isRecurring && !input.schedule);

    // Validate mutual exclusivity.
    if (isRecurring && (input.relIn || input.absAt)) {
      err.write("--every cannot be combined with --in or --at.\n");
      return 2;
    }

    // Resolve schedule and nextRunAt.
    let schedule: string;
    let nextRunAt: Date | undefined;
    let expiresAt: Date | undefined;
    let maxRuns: number | undefined;

    if (isOneOff) {
      schedule = "";
      if (input.relIn) {
        const parsed = parseDuration(input.relIn);
        if (!parsed.ok) { err.write(`${parsed.error}\n`); return 2; }
        nextRunAt = new Date(now.getTime() + parsed.ms);
      } else if (input.absAt) {
        const parsed = parseAt(input.absAt, now);
        if (!parsed.ok) { err.write(`${parsed.error}\n`); return 2; }
        nextRunAt = parsed.firesAt;
        if (nextRunAt.getTime() <= now.getTime()) {
          err.write(`--at time is in the past: ${input.absAt}\n`);
          return 2;
        }
      } else {
        err.write("one-off task requires --in or --at.\n");
        return 2;
      }
    } else if (isRecurring) {
      // Parse --every into a cron expression.
      const everyParsed = parseEvery(input.every!);
      if (!everyParsed.ok) { err.write(`${everyParsed.error}\n`); return 2; }
      schedule = everyParsed.cron;

      // Expiry is optional. If none is set, the task runs forever and the
      // agent is asked at every fire (via the hygiene footer in tick.ts)
      // whether it's still useful. Expiries are still useful for tasks
      // with a known end — they short-circuit the self-policing dance.

      // Parse expiry.
      if (input.until) {
        const u = parseAt(input.until, now);
        if (!u.ok) { err.write(`--until ${u.error}\n`); return 2; }
        expiresAt = u.firesAt;
      }
      if (input.count) {
        if (input.count < 1) { err.write("--count must be >= 1\n"); return 2; }
        maxRuns = input.count;
      }
      if (input.relFor) {
        const f = parseFor(input.relFor);
        if (!f.ok) { err.write(`--for ${f.error}\n`); return 2; }
        expiresAt = new Date(now.getTime() + f.ms);
      }

      // Enforce max 90d unless --force-long-running.
      if (!input.forceLongRunning && expiresAt) {
        const maxEnd = new Date(now.getTime() + MAX_RECURRING_DURATION_MS);
        if (expiresAt.getTime() > maxEnd.getTime()) {
          err.write(
            `recurring duration exceeds 90 days (ends ${formatLocal(expiresAt)}). ` +
            `Use --force-long-running to override.\n`,
          );
          return 2;
        }
      }
    } else {
      // Legacy: bare cron schedule (kept for back-compat).
      schedule = input.schedule ?? "";
      if (!schedule) {
        err.write("must provide --in, --at, --every, or a cron schedule.\n");
        return 2;
      }
    }

    // One voice per group: a second loop bound to the same group would post a
    // second card on every fire. Refuse, naming the live one; --replace
    // cancels it first.
    if (deliverTo !== undefined) {
      const existing = store.activeForDelivery(persona, deliverTo);
      if (existing.length > 0) {
        if (input.replace) {
          for (const t of existing) store.cancel(t.id);
          out.write(
            `cancelled ${existing.map((t) => `task ${t.id}`).join(", ")} (same group delivery)\n`,
          );
        } else {
          err.write(
            `a task is already bound to ${deliverTo}: ` +
              existing.map((t) => `task ${t.id} (${t.description})`).join(", ") +
              ". Cancel it, or pass --replace.\n",
          );
          return 2;
        }
      }
    }

    const result = store.add({
      persona,
      schedule,
      prompt: input.prompt,
      description: input.description,
      nextRunAt,
      now,
      oneOff: isOneOff,
      expiresAt,
      maxRuns,
      silent: input.silent ?? false,
      command: input.command?.trim(),
      commandSecrets,
      trusted: input.trusted === true,
      ...(deliverTo !== undefined ? { deliverTo } : {}),
      createdBy: "cli", // agent should set explicitly; fallback for humans
    });

    if (!result.ok) {
      err.write(`task add failed: ${result.error}\n`);
      return 2;
    }

    const t = result.task;

    // Write [commitment] to today's daily file. If this fails the agent
    // loses an audit-trail row — surface to stderr so the user notices,
    // not just the structured log.
    const commitErr = await writeCommitmentToDaily(config, t);
    if (commitErr) {
      err.write(
        `warning: task ${t.id} created but commitment log write failed: ${commitErr}\n`,
      );
    }

    // Mandatory echo — agent contract requires repeating this to user.
    const hasExpiry =
      t.expiresAt !== undefined || t.maxRuns !== undefined;
    const isCommandTask = Boolean(t.command);
    out.write(
      `task ${t.id} scheduled\n` +
      `  description: ${t.description}\n` +
      `  fires at:    ${formatLocal(t.nextRunAt)} (${t.nextRunAt.toISOString()})\n` +
      (t.oneOff
        ? `  type:        one-off\n`
        : `  schedule:    ${t.schedule}\n  expiry:      ${describeExpiry(t, isCommandTask)}\n`) +
      (t.trusted ? `  trust:       trusted (no judge, no sandbox)\n` : "") +
      (t.deliverTo ? `  delivery:    ${t.deliverTo} (each fire posts its final text there)\n` : "") +
      (!t.oneOff && !hasExpiry && !isCommandTask
        ? `  hygiene:     no expiry — every fire will ask if it's still needed.\n` +
          `               cancel with: phantombot task cancel ${t.id}\n`
        : ""),
    );
    return 0;
  } finally {
    if (!input.store) store.close();
  }
}

function normalizeSecrets(values: string[]): string[] {
  return [...new Set(values.map((v) => v.trim()).filter(Boolean))];
}

function isEnvName(name: string): boolean {
  return /^[A-Z_][A-Z0-9_]*$/i.test(name);
}

function describeExpiry(t: Task, isCommandTask = false): string {
  const parts: string[] = [];
  if (t.expiresAt) parts.push(`until ${formatLocal(t.expiresAt)}`);
  if (t.maxRuns !== undefined) parts.push(`${t.maxRuns} runs`);
  if (parts.length > 0) return parts.join(" or ");
  return isCommandTask
    ? "none (runs forever — command tasks do not self-review)"
    : "none (runs forever — agent self-polices)";
}

/**
 * Append a [commitment] line to today's daily memory file so the agent
 * has a second source of truth alongside the task DB. Best-effort: if
 * the write fails we return the error string so the caller can surface
 * it to the user (the task itself was already persisted).
 */
async function writeCommitmentToDaily(config: Config, t: Task): Promise<string | null> {
  try {
    const dateStr = t.nextRunAt.toISOString().slice(0, 10);
    // The task's OWN persona, not the host default: the commitment belongs in
    // the journal of whoever will have to act on it.
    const dir = personaDir(config, t.persona);
    const line = `task ${t.id}: ${t.description} — fires ${t.nextRunAt.toISOString()}${t.oneOff ? " (one-off)" : ` (recurring, ${t.schedule})`}`;
    // source: "task" — the scheduler writing about the scheduler. It is stored
    // and exported like any other entry, but recall withholds it from the
    // injected block and reports a count instead: injected inline, machine
    // bookkeeping reads as the persona's own reasoning (#461).
    const ok = await writeJournalEntry(config.memoryDbPath, dir, {
      persona: t.persona,
      date: dateStr,
      content: line,
      tags: ["commitment"],
      source: "task",
      createdAt: new Date(),
    });
    return ok ? null : "journal write failed";
  } catch (e) {
    const msg = (e as Error).message;
    // Persistent log entry too, in case stderr was redirected.
    log.warn("task: failed to write commitment to daily file", {
      taskId: t.id,
      error: msg,
    });
    return msg;
  }
}

export interface RunTaskListInput {
  includeInactive?: boolean;
  /** --persona NAME — list this persona's tasks. Default: PHANTOMBOT_PERSONA / host default. */
  persona?: string;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskList(input: RunTaskListInput = {}): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const persona = resolveTaskPersona(config, input.persona, err);
  if (!persona) return 2;
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const tasks = store.list(persona, {
      includeInactive: input.includeInactive,
    });
    if (tasks.length === 0) {
      out.write(`(no tasks for persona '${persona}')\n`);
      return 0;
    }
    for (const t of tasks) {
      // #631: a claimed task is a wake/command still running in its child —
      // show it, and distinguish a live claim from one whose runner died
      // (the next tick sweeps the stale kind automatically).
      let claimState: "running" | "stale" | undefined;
      if (t.claim) {
        claimState = store.claimIsStale(t.claim) ? "stale" : "running";
      }
      out.write(formatTaskOneLine(t, claimState) + "\n");
    }
    return 0;
  } finally {
    if (!input.store) store.close();
  }
}

export interface RunTaskShowInput {
  id: number;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskShow(input: RunTaskShowInput): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const t = store.get(input.id);
    if (!t) {
      err.write(`task ${input.id} not found\n`);
      return 1;
    }
    out.write(formatTaskFull(t));
    return 0;
  } finally {
    if (!input.store) store.close();
  }
}

export interface RunTaskCancelInput {
  id: number;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskCancel(
  input: RunTaskCancelInput,
): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const forwarded = await forwardToSandboxSession({ kind: "task-cancel", id: input.id }, out, err);
  if (forwarded !== undefined) return forwarded;
  const config = input.config ?? (await loadConfig());
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const ok = store.cancel(input.id);
    if (!ok) {
      err.write(`task ${input.id} not found (or already inactive)\n`);
      return 1;
    }
    out.write(`task ${input.id} cancelled\n`);
    return 0;
  } finally {
    if (!input.store) store.close();
  }
}

export interface RunTaskLogInput {
  id: number;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskLog(input: RunTaskLogInput): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const t = store.get(input.id);
    if (!t) {
      err.write(`task ${input.id} not found\n`);
      return 1;
    }
    const runs: TaskRunRow[] = store.taskRuns(input.id);
    out.write(formatTaskFull(t) + "\n");
    if (runs.length === 0) {
      out.write("(no runs yet)\n");
    } else {
      out.write(`--- ${runs.length} most recent runs ---\n`);
      for (const r of runs) {
        out.write(formatTaskRun(r) + "\n");
      }
    }
    return 0;
  } finally {
    if (!input.store) store.close();
  }
}

export interface RunTaskSelftestInput {
  /** --persona NAME — run the selftest under this persona. */
  persona?: string;
  config?: Config;
  store?: TaskStore;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskSelftest(
  input: RunTaskSelftestInput = {},
): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const selftestPersona = resolveTaskPersona(config, input.persona, err, {
    requireDir: true,
  });
  if (!selftestPersona) return 2;
  const store = input.store ?? (await openTaskStore(config.memoryDbPath));
  try {
    const { id, firesAt } = store.selftest(selftestPersona);
    out.write(
      `selftest task ${id} scheduled\n` +
      `  fires at: ${formatLocal(firesAt)} (${firesAt.toISOString()})\n` +
      `  verify with: phantombot task log ${id}\n` +
      `  or wait 60s and check phantombot task list\n`,
    );
    return 0;
  } catch (e) {
    err.write(`selftest failed: ${(e as Error).message}\n`);
    return 1;
  } finally {
    if (!input.store) store.close();
  }
}

function formatTaskOneLine(t: Task, claimState?: "running" | "stale"): string {
  const flag = t.active ? "" : " [inactive]";
  const type = t.oneOff ? "once" : "recur";
  const mode =
    (t.command ? " command" : "") +
    (t.trusted ? " trusted" : "") +
    (t.deliverTo ? ` group=${t.deliverTo}` : "");
  // #631: "running since" replaces "next=" while a claimed run is in flight —
  // the old line kept showing a past next_run_at with no hint anything was
  // actually running, which is how a 95-minute wedge looked like idleness.
  const running =
    claimState === "running" && t.claim
      ? `  running=${formatLocal(new Date(t.claim.claimedAt))}`
      : claimState === "stale"
        ? "  claim=STALE (runner died; next tick reclaims)"
        : "";
  return (
    `[${t.id}] ${t.description}${flag}` +
    `  type=${type}${mode}  next=${formatLocal(t.nextRunAt)}  runs=${t.runCount}` +
    (t.schedule ? `  schedule=${t.schedule}` : "") +
    running
  );
}

function formatTaskFull(t: Task): string {
  return (
    `id:           ${t.id}\n` +
    `description:  ${t.description}\n` +
    `persona:      ${t.persona}\n` +
    `type:         ${t.oneOff ? "one-off" : "recurring"}\n` +
    `schedule:     ${t.schedule || "(none — one-off)"}\n` +
    `active:       ${t.active}\n` +
    (t.trusted ? `trust:        trusted (no judge, no sandbox)\n` : "") +
    (t.deliverTo ? `delivery:     ${t.deliverTo}\n` : "") +
    `created:      ${t.createdAt.toISOString()}\n` +
    (t.claim
      ? `claim:        since ${new Date(t.claim.claimedAt).toISOString()} ` +
        `(host ${t.claim.host}, pid ${t.claim.pid})\n`
      : "") +
    `last run:     ${t.lastRunAt ? formatLocal(t.lastRunAt) : "(never)"}\n` +
    `next run:     ${formatLocal(t.nextRunAt)}\n` +
    `runs:         ${t.runCount}` +
    (t.maxRuns !== undefined ? ` / ${t.maxRuns} max` : "") + `\n` +
    `next review:  ${formatLocal(t.nextReviewAt)}\n` +
    (t.expiresAt ? `expires:      ${formatLocal(t.expiresAt)}\n` : "") +
    `reviews:      ${t.reviewCount}\n` +
    (t.command ? `--- command ---\n${t.command}\n` : "") +
    (t.command && t.commandSecrets.length > 0
      ? `secrets:      ${t.commandSecrets.join(", ")}\n`
      : "") +
    `--- prompt ---\n${t.prompt}\n`
  );
}

function formatTaskRun(r: TaskRunRow): string {
  const flag =
    r.status === "error" ? " !ERR" : r.status === "held" ? " !HELD" : "";
  const delivered = r.delivered ? " [notified]" : "";
  return (
    `  ${r.firedAt.toISOString()}  ${r.status}  exit=${r.exitCode}${flag}${delivered}\n` +
    `    ${r.outputExcerpt.slice(0, 120)}`
  );
}

export default defineCommand({
  meta: {
    name: "task",
    description:
      "Add, list, inspect or cancel scheduled tasks that survive restarts.",
  },
  subCommands: {
    add: defineCommand({
      meta: {
        name: "add",
        description:
          "Add a task. One-off by default (--in 10m or --at <time>). Recurring with --every (e.g. --every 1h) runs forever unless you add --until, --count, or --for. Add --command to run a local checker directly instead of waking the harness. Examples: phantombot task add \"Check mail\" \"mail check\" --every 1h; phantombot task add \"Poll Jira\" \"jira poll\" --every 1h --command /usr/local/bin/jira-poll --secret JIRA_API_KEY.",
      },
      args: {
        prompt: {
          type: "positional",
          required: true,
          description: "Prompt to fire at the scheduled time.",
        },
        description: {
          type: "positional",
          required: true,
          description: "Human-readable label shown by `task list`.",
        },
        schedule: {
          type: "string",
          required: false,
          description: "5-field cron expression (legacy recurring). Prefer --every.",
        },
        in: {
          type: "string",
          required: false,
          description: "Fire once after this duration (e.g. 10m, 5h, 2d).",
        },
        at: {
          type: "string",
          required: false,
          description: "Fire once at this absolute time (ISO 8601).",
        },
        every: {
          type: "string",
          required: false,
          description: "Recurring interval (e.g. 1h, 30m, 2d, 1w).",
        },
        until: {
          type: "string",
          required: false,
          description: "Optional expiry date for recurring tasks (ISO 8601). Without one, the task runs forever and self-polices at each fire.",
        },
        count: {
          type: "string",
          required: false,
          description: "Optional max number of runs for recurring tasks.",
        },
        for: {
          type: "string",
          required: false,
          description: "Optional expiry duration for recurring tasks (e.g. 30d).",
        },
        silent: {
          type: "boolean",
          required: false,
          description:
            "DEPRECATED — no-op. Scheduled task fires are silent by default; use `phantombot notify` inside the task prompt to surface anything to the user.",
          default: false,
        },
        command: {
          type: "string",
          required: false,
          description:
            "Run this shell command directly at fire time instead of invoking the harness. Use for cheap pollers/integrations; call `phantombot ask` to wake the agent or `phantombot notify` only when something is new.",
        },
        secret: {
          type: "string",
          required: false,
          description:
            "Expose this env var to the command. Repeat for each secret; command tasks do not inherit the full Phantombot env.",
        },
        trusted: {
          type: "boolean",
          required: false,
          description:
            "Run each fire as a TRUSTED turn (no threat judge, no sandbox, full host access). Agent tasks only; accepted from a trusted turn or the owner's shell, refused from pollers and sandboxed turns.",
          default: false,
        },
        group: {
          type: "string",
          required: false,
          description:
            "Bind the task to a PhantomChat group (group id or conversation key): each fire posts its final reply into that group. One active task per group; trusted turns only.",
        },
        replace: {
          type: "boolean",
          required: false,
          description: "With --group: cancel an active task already bound to the same group.",
          default: false,
        },
        "force-long-running": {
          type: "boolean",
          required: false,
          description: "Allow recurring durations beyond the 90-day default cap.",
          default: false,
        },
        persona: {
          type: "string",
          required: false,
          description:
            "Persona to file this task against. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        },
      },
      async run({ args }) {
        process.exitCode = await runTaskAdd({
          prompt: args.prompt as string,
          description: args.description as string,
          schedule: args.schedule as string | undefined,
          relIn: args.in as string | undefined,
          absAt: args.at as string | undefined,
          every: args.every as string | undefined,
          until: args.until as string | undefined,
          count: args.count ? Number(args.count) : undefined,
          relFor: args.for as string | undefined,
          silent: args.silent as boolean,
          command: args.command as string | undefined,
          commandSecrets: normalizeCliSecretArg(args.secret),
          forceLongRunning: args["force-long-running"] as boolean,
          trusted: args.trusted as boolean,
          group: args.group as string | undefined,
          replace: args.replace as boolean,
          persona: args.persona as string | undefined,
        });
      },
    }),
    list: defineCommand({
      meta: { name: "list", description: "List active tasks for a persona." },
      args: {
        all: {
          type: "boolean",
          description: "Include inactive (cancelled / stopped) tasks too.",
          default: false,
        },
        persona: {
          type: "string",
          required: false,
          description:
            "Persona whose tasks to list. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        },
      },
      async run({ args }) {
        process.exitCode = await runTaskList({
          includeInactive: args.all as boolean,
          persona: args.persona as string | undefined,
        });
      },
    }),
    show: defineCommand({
      meta: { name: "show", description: "Show full detail of one task." },
      args: {
        id: { type: "positional", required: true, description: "Task id." },
      },
      async run({ args }) {
        process.exitCode = await runTaskShow({ id: Number(args.id) });
      },
    }),
    cancel: defineCommand({
      meta: { name: "cancel", description: "Deactivate a task by id." },
      args: {
        id: { type: "positional", required: true, description: "Task id." },
      },
      async run({ args }) {
        process.exitCode = await runTaskCancel({ id: Number(args.id) });
      },
    }),
    log: defineCommand({
      meta: { name: "log", description: "Show fire history for one task." },
      args: {
        id: { type: "positional", required: true, description: "Task id." },
      },
      async run({ args }) {
        process.exitCode = await runTaskLog({ id: Number(args.id) });
      },
    }),
    selftest: defineCommand({
      meta: {
        name: "selftest",
        description:
          "Create a 60s self-test task that fires and verifies the scheduler is working.",
      },
      args: {
        persona: {
          type: "string",
          required: false,
          description:
            "Persona to run the selftest under. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        },
      },
      async run({ args }) {
        process.exitCode = await runTaskSelftest({
          persona: args.persona as string | undefined,
        });
      },
    }),
  },
});

function normalizeCliSecretArg(value: unknown): string[] {
  if (value === undefined || value === null || value === false) return [];
  if (Array.isArray(value)) return value.map(String);
  return [String(value)];
}
