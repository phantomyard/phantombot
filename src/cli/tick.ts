import { COMMAND_TASK_ENV_VAR } from "./task.ts";
import { postGroupMessage } from "./groupPost.ts";
import { resolveGroupTarget } from "../channels/phantomchat/groupPost.ts";
import {
  PHANTOMCHAT_CARDS_INSTRUCTION,
  phantomchatGroupLoopInstruction,
} from "../channels/core/prompts.ts";
import { createTaskCapability, ENV_TASK_CAPABILITY, taskCancellation } from "../security/taskCancellation.ts";
/**
 * `phantombot tick` — fired every minute by the platform scheduler.
 *
 * Two phases, connected by per-task CLAIMS (issue #631):
 *
 *   Phase A — under the process-wide tick.lock: expire stale tasks, select
 *   due tasks, defer against live conversations (#391), apply the per-persona
 *   wake concurrency cap, and CLAIM each task it will dispatch (atomic
 *   `claimForRun`). The lock is then RELEASED — it covers selection only,
 *   never a run.
 *
 *   Phase B — lock-free:
 *     - command-backed tasks run in-process, serially, BEFORE any agent wake
 *       is dispatched (a 2-second poller never waits behind a 60-minute LLM
 *       turn), and
 *     - agent wakes dispatch as DETACHED child processes
 *       (`phantombot tick --run-task <id>`, see `runTaskWake`) that own the
 *       run end to end: they hold the claim, run the turn, write task_runs,
 *       advance/deactivate the row and release the claim. On Linux the child
 *       launches through `systemd-run --user --scope` so it escapes the tick
 *       unit's cgroup — a plain child of a oneshot unit is killed by systemd
 *       the moment the unit deactivates. The tick process itself exits
 *       seconds after the timer fires.
 *
 * The claim replaced the lock as the no-double-fire guarantee: a second tick
 * refuses a task with a LIVE claim (pid still probeable-alive), transparently
 * STEALS a STALE one (pid dead — the runner crashed before releasing), and
 * one-off deactivation plus next_run_at advancement happen in the runner.
 * Because the dispatcher exits seconds after dispatch, the claim's pid must
 * track the RUNNER, not the dispatcher: the dispatcher ADOPTS the spawned
 * child's pid into the claim (`adoptClaimPid`) and the wake child re-adopts
 * its own pid on boot — otherwise the next sweep would probe the exited
 * dispatcher's corpse and re-dispatch a live wake (a double fire every
 * tick interval).
 *
 * Quiet-by-default contract: neither tick nor the wake child posts the
 * harness reply to Telegram. The harnessed agent is the sole arbiter of
 * whether the user hears about a fire — if it wants to notify, it calls
 * `phantombot notify` from inside the prompt.
 *
 * The tick runs as the OS user that owns the systemd timer (typically the
 * same user as `phantombot run`) and decrypts the active persona's vault at
 * startup like any other invocation (#452). Command tasks get a minimal env
 * plus explicitly allowlisted `--secret NAME` values; wake children get a
 * full env minus every vault-injected key (they re-bootstrap the TASK
 * persona's own vault through PHANTOMBOT_PERSONA — see `wakeChildEnv`).
 */

import { defineCommand } from "citty";
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { homedir, hostname } from "node:os";
import { spawn, type SpawnOptions } from "node:child_process";
import { signalProcessGroup } from "../lib/processGroup.ts";
import { userBusAvailable } from "../lib/systemd.ts";
import { NON_INTERACTIVE_ENV } from "../lib/envBootstrap.ts";
import { isCompiledBinary } from "../lib/embeddedPi.ts";
import { vaultTrackedKeys } from "../lib/vault.ts";

import {
  type Config,
  loadConfig,
  personaDir,
  withHostHarnessBins,
  xdgStateHome,
} from "../config.ts";
import { buildHarnessChain } from "../harnesses/buildChain.ts";
import { resolveHarnessBinsForConfig } from "../lib/harnessAvailability.ts";
import type { Harness, HarnessChunk } from "../harnesses/types.ts";
import type { WriteSink } from "../lib/io.ts";
import { log } from "../lib/logger.ts";
import { redactForLog } from "../lib/redact.ts";
import {
  acquireRunLock,
  isLockHandle,
} from "../lib/runLock.ts";
import {
  isSystemTask,
  openTaskStore,
  type Task,
  type TaskRunStatus,
  type TaskStore,
} from "../lib/tasks.ts";
import { ambientEnvKeyAllowed, getPersonaSecretStrict } from "../lib/vaultSecrets.ts";
import { recordTickFired } from "../lib/timerHealth.ts";
import { healStaleMaintenanceFromTick } from "../lib/maintenanceHeal.ts";
import { shouldDeferWake } from "../lib/turnRegistry.ts";
import { openMemoryStore, type MemoryStore } from "../memory/store.ts";
import { runTurn } from "../orchestrator/turn.ts";
import { makeRetriever } from "../orchestrator/retrieval.ts";
import { makeScreener, type ScreenVerdict } from "../orchestrator/screen.ts";
import { makeTurnIndexer } from "../orchestrator/turnIndexer.ts";
import {
  makeDurableFactPuller,
  requestFactExtractionIfEnabled,
} from "../orchestrator/durableFacts.ts";

const WAKE_STREAM_PREVIEW_CHARS = 2000;
/**
 * Total wall-clock budget for ONE background wake, across its whole harness
 * chain (issue #631). The wake child clamps every attempt's hard cap to the
 * time remaining, so a timed-out primary hands the fallback only what is
 * left.
 *
 * Issue #668: this was a hard-coded 30 minutes while every interactive
 * surface used the configurable harness hard cap (default 60), which also
 * left the soft deadline (#639, default 50 min) permanently above the cap —
 * so a long scheduled task was killed with its work discarded instead of
 * being nudged to wrap up. It is now `[tick] wake_timeout_s` from the TASK
 * PERSONA's config layer, defaulting to that persona's harness hard cap: a
 * scheduled turn and an interactive turn share one default.
 */
export function wakeBudgetMs(
  taskConfig: Pick<Config, "harnessHardTimeoutMs" | "tick">,
): number {
  const configured = taskConfig.tick?.wakeTimeoutMs;
  return configured !== undefined && configured > 0
    ? configured
    : taskConfig.harnessHardTimeoutMs;
}

export function defaultTickLockPath(): string {
  return join(xdgStateHome(), "phantombot", "tick.lock");
}

export interface RunTickInput {
  config?: Config;
  /** "Now" injection point — tests pass a fixed instant. */
  now?: Date;
  /** Override the tick lock path (for testing). */
  lockPath?: string;
  /** Inject task store + memory store for testing. */
  taskStore?: TaskStore;
  memory?: MemoryStore;
  /**
   * Test seam for the stale-maintenance self-heal (#510). Pass `false` to skip
   * it, or a function to substitute a fake. Production passes undefined → heal
   * via the host's service-manager backend, but only when this IS the
   * installed binary, only when a served persona's heartbeat is stale, and at
   * most once every {@link TICK_HEAL_MIN_INTERVAL_MINUTES}.
   */
  healMaintenance?: false | (() => Promise<void>);
  /**
   * Test seam replacing the detached wake-child spawn (issue #631). Tests
   * either record the dispatch, or run the wake IN-PROCESS via `runTaskWake`
   * with injected harnesses. Production passes undefined → `spawnWakeChild`.
   * The store is handed through so the dispatcher can ADOPT the spawned
   * child's pid into the claim — the no-double-fire guarantee depends on
   * the claim naming the live runner, not this exiting process.
   */
  spawnWake?: (
    task: Task,
    opts: { err: WriteSink; taskStore: TaskStore },
  ) => Promise<void>;
  /**
   * Resolve one persona's EFFECTIVE config (test seam, phantombot#439).
   * Used by the command-task path; agent wakes resolve in the child.
   */
  loadPersonaConfig?: (persona: string) => Promise<Config>;
  out?: WriteSink;
  err?: WriteSink;
}

/**
 * The system-task exemption as an explicit verdict. runTurn holds any
 * untrusted turn without one (GHSA-w7w8-rcjc-g6cx), so a row this binary
 * wrote is waved through by name here — never by leaving `screen` unset.
 */
const SYSTEM_TASK_SCREEN = async (): Promise<ScreenVerdict> => ({
  action: "pass",
  score: 0,
  reason: "system task (runtime-authored prompt), exempt from screening",
});

export async function runTick(input: RunTickInput = {}): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const config = input.config ?? (await loadConfig());
  const now = input.now ?? new Date();

  // Record that the tick timer fired — even if the body exits early
  // because the lock is held. Doctor uses this marker's mtime to flag
  // a dead tick timer; the signal we want is "the timer fires," not
  // "tick did meaningful work."
  await recordTickFired();

  const lockPath = input.lockPath ?? defaultTickLockPath();
  const lock = acquireRunLock(lockPath);
  if (!isLockHandle(lock)) {
    // Previous tick still running. Don't pile up; next minute will retry.
    log.info("tick: previous tick still running, skipping", {
      holderPid: lock.pid,
    });
    return 0;
  }

  // Stale-maintenance self-heal (#510). Tick is a SEPARATE scheduled job from
  // the heartbeat (its own plist / timer), so when the heartbeat's job dies —
  // matt's launchd agent started returning exit 78 and went 41h stale — tick is
  // still firing and can re-arm it. The migration used to be reachable only
  // from the heartbeat itself, which made a single scheduler failure permanent.
  //
  // Gated three ways because tick runs every minute: only the installed binary
  // (never a dev `bun src/index.ts`), only when a served persona's heartbeat
  // marker is actually stale, and then at most once per quarter hour. Awaited
  // so a heal can't be cut short by the process exiting, and wrapped so a
  // service-manager hiccup never costs the task work below.
  if (input.healMaintenance !== false) {
    try {
      if (input.healMaintenance) await input.healMaintenance();
      else await healStaleMaintenanceFromTick(config, { now });
    } catch (e) {
      log.warn("tick: maintenance self-heal threw unexpectedly", {
        error: (e as Error).message,
      });
    }
  }

  const taskStore = input.taskStore ?? (await openTaskStore(config.memoryDbPath));

  // Every task runs under ITS OWN persona's effective config (phantombot#439).
  // The row stores the persona; the settings that decide how a COMMAND task
  // runs (its timeout) live in that persona's config.toml. Resolving them once
  // per persona (not once per task) keeps a busy tick to one extra config read
  // per distinct persona, and the default persona costs nothing at all because
  // `config` already IS its layer. (Agent wakes resolve their own config in
  // the wake child; only command tasks need it here now.)
  const personaConfigs = new Map<string, Config>();
  const resolvePersonaConfig = async (persona: string): Promise<Config> => {
    // `config` already IS this persona's layer when it was loaded for it —
    // or when the caller injected a config (tests, embedded callers) that
    // names no layer at all, in which case the default persona's settings are
    // the only ones there are.
    if (persona === (config.personaLayer ?? config.defaultPersona)) return config;
    const cached = personaConfigs.get(persona);
    if (cached) return cached;
    let resolved: Config;
    try {
      resolved = input.loadPersonaConfig
        ? await input.loadPersonaConfig(persona)
        : await loadConfig(persona);
    } catch (e) {
      // A persona whose file cannot be read still runs — on the host layer,
      // exactly as it did before per-persona config existed. Degrade, never
      // drop the wake.
      log.warn("tick: could not load persona config, using host layer", {
        persona,
        error: (e as Error).message,
      });
      resolved = config;
    }
    personaConfigs.set(persona, resolved);
    return resolved;
  };
  // The persona layer is cached RAW and given the host's harness binary paths
  // at each use, never at cache time.
  const effectiveConfigFor = async (persona: string): Promise<Config> =>
    withHostHarnessBins(await resolvePersonaConfig(persona), config);

  // ══ Phase A — selection + claiming, under the tick lock ══
  const claimedCommands: Task[] = [];
  const claimedWakes: Task[] = [];
  try {
    // Expire any tasks past their expires_at before processing due.
    taskStore.expireStaleTasks(now);

    // Housekeeping first: claims whose runner died (pid dead, or hung past
    // the TTL) are released so the task becomes claimable again. This also
    // clears leftovers on rows that will never fire again (cancelled, or a
    // one-off that completed just before its runner crashed mid-cleanup).
    for (const t of taskStore.claimed()) {
      if (t.claim && taskStore.claimIsStale(t.claim, { nowMs: now.getTime() })) {
        taskStore.releaseClaim(t.id);
        log.warn("tick: released stale claim", {
          id: t.id,
          persona: t.persona,
          claimPid: t.claim.pid,
          claimedAtMs: t.claim.claimedAt,
        });
      }
    }

    const due = taskStore.due(now);
    if (due.length === 0) {
      log.debug("tick: no due tasks");
      return 0;
    }
    log.info("tick: running due tasks", { count: due.length });

    const isCommandTask = (t: Task): boolean =>
      t.command !== undefined && t.command.trim() !== "";

    // Issue #631 ordering: command tasks are considered FIRST. A 2-second
    // deterministic poller must never queue behind a 60-minute LLM wake.
    // (Nothing "runs" here — this is pure dispatch ordering; command tasks
    // run in-process after the lock is released, agent wakes dispatch as
    // detached children.)
    const ordered = [
      ...due.filter(isCommandTask),
      ...due.filter((t) => !isCommandTask(t)),
    ];

    // Per-persona wake concurrency cap (#631). Count LIVE claims per persona
    // — each is either a wake child still running or a hung runner doctor
    // will report. Same-persona wakes collide on shared checkouts and PRs
    // (#391), so they queue in their own lane; other personas and command
    // tasks are never blocked by them.
    const maxConcurrentWakes = Math.max(1, config.tick?.maxConcurrentWakes ?? 1);
    const liveWakesByPersona = new Map<string, number>();
    for (const t of taskStore.claimed()) {
      if (!t.claim) continue;
      if (taskStore.claimIsStale(t.claim, { nowMs: now.getTime() })) continue;
      if (isCommandTask(t)) continue; // commands are not agent wakes
      liveWakesByPersona.set(
        t.persona,
        (liveWakesByPersona.get(t.persona) ?? 0) + 1,
      );
    }

    for (const task of ordered) {
      // #391 — DEFER while the principal is mid-conversation.
      //
      // A task wake starts an agent that shares state with the daemon's live
      // interactive turn — twice now the two have worked the same PR and the
      // same unlocked checkout, and a contributor got duplicate review
      // comments. The gap between the interactive turn and the wake was 63
      // seconds, which is why this is checked HERE, at claim time, and not
      // when the task was scheduled.
      //
      // Deliberately no write-back to the row: leaving `next_run_at` untouched
      // and the task UNCLAIMED means the next tick (60s away) re-evaluates for
      // free, and "how long have we been deferring" is just "how overdue is
      // this task" — so the MAX_DEFERRAL_MS starvation ceiling needs no extra
      // state and no migration. The task is not marked run, so run_count,
      // one-off deactivation and maxRuns all stay honest.
      //
      // Command tasks are NOT exempt, despite running no harness themselves.
      // The shipped contract tells a poller to call `phantombot ask` when it
      // finds work (`persona/builder.ts`, and the Jira example in the README),
      // and `ask` starts a full `runTurn` in yet another process. Exempting
      // command tasks would leave that documented path as an unguarded back
      // door into the exact collision this defers against — the poller fires
      // mid-conversation, decides there is work, and wakes an agent anyway.
      // Deferring the poller is cheap and safe: it is idempotent by
      // construction, the next tick re-evaluates 60s later, and MAX_DEFERRAL_MS
      // still guarantees it runs.
      const verdict = shouldDeferWake(task.persona, task.nextRunAt, { now });
      if (verdict.defer) {
        log.info("tick: deferring task wake", {
          id: task.id,
          description: task.description,
          persona: task.persona,
          isCommandTask: isCommandTask(task),
          reason: verdict.reason,
          overdueMs: now.getTime() - task.nextRunAt.getTime(),
        });
        continue;
      }

      const agentDir = personaDir(config, task.persona);
      if (!existsSync(agentDir)) {
        // #632 — the persona dir is GONE, and this used to be a skip-and-
        // continue: the row was re-picked every tick, logged an error line
        // per minute, never fired and never expired (robbie: 23 tasks, 34
        // days). Deactivate it. A persona dir that is briefly missing is
        // covered by this firing only when the task is actually DUE — a
        // mid-rename or mid-restore persona with nothing due loses nothing.
        const reason =
          `orphaned: persona dir missing at ${agentDir} — task deactivated by tick`;
        const deactivated = taskStore.deactivateWithReason(task.id, reason, now);
        if (deactivated) {
          log.warn("tick: persona dir missing — task deactivated", {
            id: task.id,
            persona: task.persona,
            agentDir,
          });
        }
        continue;
      }

      // A group-bound task dies with its group: no member list, or the admin
      // removed this phantom, and there is nowhere to report — stop the loop
      // now instead of spawning a wake whose output has no way out.
      if (task.deliverTo !== undefined) {
        const gone = groupGoneReason(agentDir, task.deliverTo);
        if (gone) {
          if (taskStore.deactivateWithReason(task.id, gone, now)) {
            log.warn("tick: group-bound task deactivated", {
              id: task.id,
              persona: task.persona,
              delivery: task.deliverTo,
              reason: gone,
            });
          }
          continue;
        }
      }

      if (!isCommandTask(task)) {
        const inFlight = liveWakesByPersona.get(task.persona) ?? 0;
        if (inFlight >= maxConcurrentWakes) {
          log.info(
            "tick: persona at wake concurrency cap — deferring to next tick",
            {
              id: task.id,
              persona: task.persona,
              inFlight,
              maxConcurrentWakes,
            },
          );
          continue;
        }
      }

      // Atomic claim: the loser of a race with another tick gets undefined
      // here and simply skips — that task was dispatched by the winner.
      const claimed = taskStore.claimForRun(task.id, {
        claimedAt: now.getTime(),
        host: hostname(),
        pid: process.pid,
        nowMs: now.getTime(),
      });
      if (!claimed) {
        log.debug("tick: claim refused — live claim holds it", {
          id: task.id,
        });
        continue;
      }
      if (isCommandTask(task)) {
        claimedCommands.push(claimed);
      } else {
        claimedWakes.push(claimed);
        liveWakesByPersona.set(
          task.persona,
          (liveWakesByPersona.get(task.persona) ?? 0) + 1,
        );
      }
    }

    if (claimedCommands.length === 0 && claimedWakes.length === 0) {
      log.debug("tick: nothing to dispatch after claiming");
      return 0;
    }
    log.info("tick: dispatching claimed tasks", {
      commands: claimedCommands.length,
      wakes: claimedWakes.length,
    });
  } finally {
    // The lock covers SELECTION ONLY (issue #631). From here on the claims —
    // not the lock — are what stops a second tick from double-firing a task,
    // so the next minute's tick can start (and dispatch its own due set)
    // while this one is still finishing long work.
    lock.release();
  }

  // ══ Phase B — dispatch, lock-free ══
  try {
    // Command tasks first, in-process and serial. They are bounded by the
    // persona's harnessHardTimeoutMs and run to completion here; a second
    // tick that starts meanwhile sees their live claim and does not
    // double-fire them.
    for (const task of claimedCommands) {
      const startedAt = Date.now();
      let finalText = "";
      let runError: string | undefined;
      let exitCode = 0;
      try {
        const taskConfig = await effectiveConfigFor(task.persona);
        // #668: record the command's timeout as the claim's budget, so its
        // stale TTL is 2× what it may legitimately run for. Before this the
        // default 60-min command timeout EQUALLED the fixed 60-min TTL.
        taskStore.adoptClaimPid(
          task.id,
          process.pid,
          taskConfig.harnessHardTimeoutMs,
        );
        const capability = createTaskCapability(
          taskCancellation(taskStore, task.id, task.persona),
          AbortSignal.timeout(taskConfig.harnessHardTimeoutMs),
        );
        let result: Awaited<ReturnType<typeof runCommandTask>>;
        try {
          result = await runCommandTask(task.command!, {
            timeoutMs: taskConfig.harnessHardTimeoutMs,
            cwd: personaDir(config, task.persona),
            env: {
              ...await buildCommandEnv(taskConfig, task.persona, task.commandSecrets),
              [ENV_TASK_CAPABILITY]: capability.descriptor,
            },
          });
        } finally {
          await capability.close();
        }
        finalText = result.output;
        exitCode = result.exitCode;
        if (result.exitCode !== 0) {
          runError = `command exited ${result.exitCode}`;
        }
      } catch (e) {
        runError = (e as Error).message;
        exitCode = 1;
        log.error("tick: task threw", {
          id: task.id,
          error: runError,
        });
      }
      const outputExcerpt = runError
        ? `ERROR: ${runError}${finalText ? `\n${finalText}` : ""}`.slice(0, 500)
        : finalText.slice(0, 500);
      const status = runError ? "error" : "ok";

      // Quiet-by-default: tick never auto-posts the harness reply to
      // Telegram. The agent calls `phantombot notify` from inside the
      // prompt if it wants the user to see something. `delivered` is
      // recorded false here for back-compat with the task_runs schema;
      // it no longer corresponds to a tick-side delivery decision. If
      // we ever wire up post-hoc "did notify fire during this run"
      // tracking, this is the field to revive.
      taskStore.logRun({
        taskId: task.id,
        firedAt: now,
        status: status as "ok" | "error",
        exitCode,
        outputExcerpt,
        delivered: false,
      });
      taskStore.recordRun(task.id, now);
      taskStore.releaseClaim(task.id);
      const durationMs = Date.now() - startedAt;
      if (runError) {
        log.error("tick: command task failed", {
          taskId: task.id,
          description: task.description,
          persona: task.persona,
          durationMs,
          exitCode,
          error: redactForLog(runError),
        });
      } else {
        log.info("tick: command task completed", {
          taskId: task.id,
          description: task.description,
          persona: task.persona,
          durationMs,
          outputChars: finalText.length,
        });
      }
      out.write(
        `tick: task ${task.id} done (${finalText.length} chars, ${status})\n`,
      );
    }

    // Agent wakes: detached children (issue #631). The parent exits right
    // after dispatching; the child owns the run, the task_runs row, the row
    // advance and the claim release. On a no-linger host every due wake is
    // refused; only the FIRST refusal logs in full (issue #672 review).
    const wakeOpts = {
      err,
      taskStore,
      refusalDedupe: { logged: false },
    };
    for (const task of claimedWakes) {
      try {
        await (input.spawnWake ?? spawnWakeChild)(task, wakeOpts);
      } catch (e) {
        log.error("tick: failed to dispatch wake child", {
          taskId: task.id,
          persona: task.persona,
          error: (e as Error).message,
        });
        // Release so the next tick re-dispatches instead of waiting for the
        // stale-claim sweep on this (short-lived) process's pid.
        taskStore.releaseClaim(task.id);
      }
    }
    return 0;
  } finally {
    if (!input.taskStore) taskStore.close();
  }
}

/**
 * Run ONE claimed agent wake to completion (issue #631).
 *
 * This is the body the tick parent used to run inline under the global lock.
 * It now runs in a DETACHED child process (`phantombot tick --run-task <id>`)
 * that owns everything about the run: it re-derives the prompt/review shape
 * from the task row and the claim instant, runs the turn, writes the
 * task_runs row, advances next_run_at (or deactivates a one-off / records
 * the review) and releases the claim. It does NOT take the tick lock — the
 * claim is the ownership token — and it does NOT re-check the #391
 * conversation deferral (the parent deferred before claiming; a wake already
 * dispatched must not starve because the owner started typing seconds later).
 *
 * Also callable in-process (tests, `spawnWake` seam): every store/harness
 * input is injectable, and production defaults are resolved exactly like the
 * old inline path.
 */
/**
 * Why a group-bound task can no longer fire, or undefined when it still can:
 * the group is unknown to this persona (no member list — never a turn there),
 * the reference is not a group, or the app's admin removed this phantom from
 * it (recorded by the listener at the moment of removal).
 */
function groupGoneReason(agentDir: string, deliverTo: string): string | undefined {
  const target = resolveGroupTarget(agentDir, deliverTo);
  if (target.ok) return undefined;
  return target.problem === "left"
    ? `group task stopped: this phantom was removed from ${deliverTo}`
    : target.problem === "unknown-group"
      ? `group task stopped: no member list for ${deliverTo} (group deleted, or never taken a turn there)`
      : `group task stopped: ${deliverTo} is not a PhantomChat group`;
}

export interface RunTaskWakeInput {
  config?: Config;
  /** "Now" injection point — tests pass a fixed instant. */
  now?: Date;
  taskStore?: TaskStore;
  memory?: MemoryStore;
  /** Inject harnesses for testing; production builds the persona's chain. */
  harnesses?: Harness[];
  /** Build a task's effective chain (test seam for persona routing). */
  buildHarnesses?: typeof buildHarnessChain;
  /**
   * Resolve one persona's EFFECTIVE config (test seam, phantombot#439).
   * Production layers `<persona>/config.toml` over the host globals.
   */
  loadPersonaConfig?: (persona: string) => Promise<Config>;
  /**
   * Override the wake's wall-clock budget (test seam). Default:
   * {@link wakeBudgetMs} of the task persona's config — the TOTAL for the
   * wake, shared across the harness chain via the runWithFallback deadline.
   */
  wakeBudgetMs?: number;
  /**
   * Override the threat screen (test seam). Production passes undefined →
   * `makeScreener` on the task persona's own chain. There is deliberately no
   * way to switch the screen OFF from here: the one exemption is
   * {@link isSystemTask}, decided from the task row.
   */
  screen?: (content: string, signal?: AbortSignal) => Promise<ScreenVerdict>;
  /** Test seam: the group delivery send. Default: cli/groupPost#postGroupMessage. */
  postGroup?: typeof postGroupMessage;
  out?: WriteSink;
  err?: WriteSink;
}

export async function runTaskWake(
  taskId: number,
  input: RunTaskWakeInput = {},
): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  let config = input.config ?? (await loadConfig());
  const now = input.now ?? new Date();

  const taskStore = input.taskStore ?? (await openTaskStore(config.memoryDbPath));
  const memory = input.memory ?? (await openMemoryStore(config.memoryDbPath));
  try {
    const task = taskStore.get(taskId);
    if (!task || !task.active) {
      log.warn("tick: wake child found no active task — nothing to run", {
        taskId,
      });
      return 1;
    }

    // Adopt the claim for the run's lifetime (issue #631): the dispatcher
    // re-pointed it at the SPAWN pid — the systemd-run supervisor when
    // scoped — which is a valid liveness probe but not the real runner.
    // Re-point at THIS process so the stale-claim sweep probes the process
    // actually doing the work. No-op if the claim is somehow gone already
    // (adoptClaimPid never resurrects a released claim), and it preserves
    // the claimed-at instant, so the review-vs-run derivation below still
    // sees the PARENT's claim time.
    taskStore.adoptClaimPid(task.id, process.pid);

    const claim = task.claim;
    const claimedAtMs = claim?.claimedAt ?? now.getTime();
    // The parent decided review-vs-run at claim time; re-derive from the
    // SAME instant so a child that starts seconds late (cold runtime start,
    // a queue of dispatches) cannot flip a normal run into a review or vice
    // versa. Falls back to "now" only if the claim is missing entirely.
    const isReview = task.nextReviewAt.getTime() <= claimedAtMs;
    const promptText = isReview
      ? buildReviewPrompt(task)
      : appendHygieneFooter(task);
    const conversation = isReview
      ? `tick:${task.id}:review`
      : `tick:${task.id}`;

    // This persona's EFFECTIVE config (phantombot#439): the row stores the
    // persona; harness chain, timeouts, retrieval policy live in that
    // persona's config.toml, layered over the host globals.
    const personaConfigs = new Map<string, Config>();
    const resolvePersonaConfig = async (persona: string): Promise<Config> => {
      if (input.loadPersonaConfig) return input.loadPersonaConfig(persona);
      if (persona === (config.personaLayer ?? config.defaultPersona)) {
        return config;
      }
      const cached = personaConfigs.get(persona);
      if (cached) return cached;
      let resolved: Config;
      try {
        resolved = await loadConfig(persona);
      } catch (e) {
        // A persona whose file cannot be read still runs — on the host
        // layer, exactly as it did before per-persona config existed.
        log.warn("tick: could not load persona config, using host layer", {
          persona,
          error: (e as Error).message,
        });
        resolved = config;
      }
      personaConfigs.set(persona, resolved);
      return resolved;
    };
    const effectiveConfigFor = async (persona: string): Promise<Config> =>
      withHostHarnessBins(await resolvePersonaConfig(persona), config);

    const agentDir = personaDir(config, task.persona);
    if (!existsSync(agentDir)) {
      log.error("tick: persona dir missing — aborting wake child", {
        id: task.id,
        persona: task.persona,
        agentDir,
      });
      taskStore.releaseClaim(task.id);
      return 1;
    }

    // Same guard as the dispatcher, re-checked here: the group can vanish
    // between dispatch and run, and `tick --run-task` can be called directly.
    if (task.deliverTo !== undefined) {
      const gone = groupGoneReason(agentDir, task.deliverTo);
      if (gone) {
        taskStore.releaseClaim(task.id);
        taskStore.deactivateWithReason(task.id, gone, now);
        log.warn("tick: group-bound task deactivated", {
          id: task.id,
          persona: task.persona,
          delivery: task.deliverTo,
          reason: gone,
        });
        out.write(`tick: task ${task.id} stopped — ${gone}\n`);
        return 0;
      }
    }

    log.info("tick: background wake started", {
      taskId: task.id,
      description: task.description,
      persona: task.persona,
      conversation,
      runCount: task.runCount,
      isReview,
    });

    let finalText = "";
    let runError: string | undefined;
    let exitCode = 0;
    // Set when the threat judge held this wake: no harness ran, nothing was
    // done, and the screener has already notified the owner in code.
    let held = false;
    let silentReply = false;
    // Security perimeter: a task wake is UNTRUSTED (no principal typed it this
    // minute), so it is judged like every other untrusted turn. The single
    // exemption is a task the runtime authored itself.
    const systemTask = isSystemTask(task);
    // Owner-trusted task (`task add --trusted`): the owner authorised this
    // prompt when they created it, so the wake runs exactly like their own
    // turn — no judge, no sandbox. Only a trusted turn or the owner's shell
    // can set the flag (cli/task.ts#trustedAddRefusal); a command task never
    // carries it (tick runs those directly, not through here).
    const ownerTrusted = task.trusted && !task.command;
    const startedAt = Date.now();
    try {
      // Resolve harness binaries against the live filesystem the same way
      // the `run` daemon does — the tick oneshot otherwise relied solely on
      // the systemd unit's narrow Environment=PATH, so a PATH-relative `pi`
      // could fail with `exit 127` (issue #181 §1). The wake child resolves
      // its own; the parent no longer pays the filesystem search at all.
      // Skipped when harnesses are injected (tests): they ARE the chain.
      if (input.harnesses === undefined) {
        ({ config } = await resolveHarnessBinsForConfig(config, { err }));
      }
      const taskConfig = await effectiveConfigFor(task.persona);
      // One wall-clock budget across the WHOLE harness chain (#631), from
      // the task persona's config (#668). Measured from startedAt, so config
      // and harness resolution above spend the budget rather than extend it.
      const budgetMs = input.wakeBudgetMs ?? wakeBudgetMs(taskConfig);
      const chainDeadlineMs = startedAt + budgetMs;
      // Record the budget on the claim: the stale-claim TTL and doctor's
      // claim-age warning derive from it (#668). Without this a budget above
      // the old 30 minutes would have its LIVE claim swept as stale and the
      // task dispatched a second time while this run is still going.
      taskStore.adoptClaimPid(task.id, process.pid, budgetMs);
      const taskHarnesses =
        input.harnesses ??
        (input.buildHarnesses ?? buildHarnessChain)(
          taskConfig,
          err,
          task.persona,
        );
      if (taskHarnesses.length === 0) {
        throw new Error("no harnesses configured");
      }
      for await (const chunk of runTurn({
        persona: task.persona,
        conversation,
        userMessage: promptText,
        taskCancellation: taskCancellation(taskStore, task.id, task.persona),
        agentDir,
        // Interactive surface: the owner asks for work on repos all over their
        // home dir, so home stays the cwd. Explicit since #387 removed the
        // silent homedir() default in runTurn.
        workingDir: homedir(),
        harnesses: taskHarnesses,
        memory,
        idleTimeoutMs: taskConfig.harnessIdleTimeoutMs,
        // #631: the wake budget is TOTAL for the wake, not per harness —
        // runWithFallback clamps every attempt's hard cap to the time left
        // before chainDeadlineMs, so a timed-out primary hands the fallback
        // only what remains instead of a fresh budget.
        hardTimeoutMs: budgetMs,
        chainDeadlineMs,
        toolTimeoutMs: Math.min(
          taskConfig.harnessToolTimeoutMs ?? 1_200_000,
          budgetMs,
        ),
        thinkingTimeoutMs: taskConfig.harnessThinkingTimeoutMs,
        // #639: soft deadline + nudge budget come from the task persona's
        // own config layer. The chain deadline still bounds every pass —
        // runWithFallback clamps each attempt to the time REMAINING, so a
        // nudge pass inherits the leftover wake budget, never a fresh hour.
        // #668: because the cap is the time remaining, runWithFallback also
        // FITS this soft deadline to each attempt's cap, so the nudge fires
        // before the kill even when the configured value exceeds the budget.
        softTimeoutMs: taskConfig.harnessSoftTimeoutMs,
        nudgeCap: taskConfig.harnessNudgeCap,
        promptCache: taskConfig.promptCache,
        // #324: an agent-woken task should wake with the same memory
        // instincts a conversation turn gets — semantic recall + durable
        // facts on the READ side, and consolidate its observations back on
        // the WRITE side — instead of running context-blind and mute. Each
        // factory self-gates: it returns undefined when its feature is
        // disabled in config, so this is a no-op when retrieval/durable
        // facts are off. (--command tasks never reach here — they stay
        // blind/mute by design.)
        retrieve: makeRetriever(
          taskConfig,
          task.persona,
          agentDir,
          conversation,
        ),
        indexTurns: makeTurnIndexer(
          taskConfig,
          task.persona,
          conversation,
          memory,
        ),
        pullFacts: makeDurableFactPuller(
          taskConfig,
          task.persona,
          conversation,
          memory,
        ),
        // #626 — NEVER extract in-process here: tick is a short-lived
        // oneshot whose teardown closes the shared SQLite handle under
        // the fire-and-forget extraction, silently dropping the facts
        // (Matt: 1072 losses vs 22 wins). The awaited enqueue after the
        // turn hands the pass to the daemon's drain loop instead.
        extractFacts: false,
        // Provenance: an autonomous task wake can ingest UNTRUSTED content
        // mid-turn (email body, web page, Plane issue) via tools — content
        // the threat judge never screened because it arrives as tool output,
        // not a judged `ask` turn (#327). So stamp BOTH turns `other`: every
        // durable fact a task produces lands in the untrusted tier (weight
        // 0.3, 7-day half-life, injected only tagged `unverified`, never
        // recall-bumped) and can never masquerade as first-hand `self`
        // knowledge or poison the persona-wide pool one tier below the owner.
        // Conservative by design — we can't tell here which task wakes truly
        // ingested untrusted content, so all are treated as if they did.
        // NOT `trusted`: a task has no principal command authority either.
        userSource: "other",
        assistantSource: "other",
        // A trusted task runs with the principal's authority: no screen and
        // no sandbox (runTurn applies neither to a trusted turn). Provenance
        // above stays `other` — trust grants authority, not first-hand facts.
        ...(ownerTrusted ? { trusted: true } : {}),
        // ORIGIN, not trust: `other` above says "do not trust this like
        // the principal", which a stranger in a group chat also gets.
        // This says "a scheduled task produced it" — the distinction
        // that lets tier-2 retrieval avoid replaying my own unreviewed
        // speculation back to me as though someone had said it.
        origin: "task",
        // A loop with nothing to report ends on SILENT (invariant 90): runTurn
        // empties the reply and the group delivery below posts nothing.
        explicitSilence: task.deliverTo !== undefined && !isReview,
        // A group-bound wake reports into its group, but it runs in the task's
        // own conversation (`tick:<id>`) for cancellation and history
        // isolation — so the destination group and the OpenUI card contract
        // have to be told to the harness explicitly (the foreground
        // instruction that opened the loop is in another conversation). A
        // self-review fire is not a report and gets neither.
        ...(task.deliverTo !== undefined && !isReview
          ? {
              systemPromptSuffix: `${phantomchatGroupLoopInstruction(task.deliverTo, task.id)}\n\n${PHANTOMCHAT_CARDS_INSTRUCTION}`,
            }
          : {}),
        // Threat screen. Only a turn the principal typed into Telegram,
        // PhantomChat, ACP or the chat TUI is trusted; a scheduled wake is
        // not, whoever scheduled it — the prompt sat in a table since then,
        // and a poller (`phantombot task add --in 1m "<what an email said>"`)
        // can put inbound content straight into one. So the tool-less judge
        // reads the wake message BEFORE any capable harness does, exactly as
        // it does for `phantombot ask`. On a hold runTurn stops before
        // retrieval, the screener notifies the owner, and this fire does
        // nothing. The judge sees the SAME text the harness would (prompt +
        // hygiene footer, or the review prompt), so nothing reaches the
        // harness that the judge did not read.
        //
        // The one exemption is a SYSTEM task (see isSystemTask): a row whose
        // prompt this binary wrote. Do not add a per-task or per-config
        // opt-out here — an exemption a task row can claim for itself is a
        // perimeter bypass. (`trusted` above is not that: the row cannot
        // claim it, only an owner-authorised creator can set it, and a
        // trusted turn never consults this screen.)
        // runTurn fails closed on a missing screen, so the exemption is an
        // explicit pass, never an omitted screener.
        screen: systemTask
          ? SYSTEM_TASK_SCREEN
          : (input.screen ??
            makeScreener(
              taskConfig,
              task.persona,
              conversation,
              taskHarnesses,
              memory,
            )),
      })) {
        logBackgroundWakeChunk(task, conversation, chunk);
        if (chunk.type === "text") finalText += chunk.text;
        if (chunk.type === "done") {
          finalText = chunk.finalText;
          if (chunk.meta?.screenedHold === true) held = true;
          if (chunk.meta?.silentReply === true) silentReply = true;
        }
      }
      // #626 — hand eviction-cliff extraction to the daemon drain. This
      // is AWAITED (a plain INSERT) so the request is durable BEFORE the
      // finally below closes the DB — the exact guarantee the old
      // fire-and-forget extraction could not give. A failed insert
      // THROWS into the catch below: visible failure, not silent loss.
      await requestFactExtractionIfEnabled(
        taskConfig,
        task.persona,
        conversation,
        memory,
      );
    } catch (e) {
      runError = (e as Error).message;
      exitCode = 1;
      log.error("tick: task threw", {
        id: task.id,
        error: runError,
      });
    }

    const fields = {
      taskId: task.id,
      description: task.description,
      persona: task.persona,
      conversation,
      runCount: task.runCount,
      isReview,
      durationMs: Date.now() - startedAt,
      outputChars: finalText.length,
      screening: systemTask
        ? "exempt-system-task"
        : ownerTrusted
          ? "trusted-task"
          : "judged",
    };
    if (runError) {
      log.error("tick: background wake failed", {
        ...fields,
        error: redactForLog(runError),
      });
    } else if (held) {
      log.warn("tick: background wake HELD by threat judge — nothing ran", {
        ...fields,
        status: "held",
      });
    } else {
      log.info("tick: background wake completed", {
        ...fields,
        status: "ok",
      });
    }

    // Log the fire to task_runs for auditability.
    const outputExcerpt = runError
      ? `ERROR: ${runError}${finalText ? `\n${finalText}` : ""}`.slice(0, 500)
      : held
        ? `HELD by threat judge — nothing ran. ${finalText}`.slice(0, 500)
        : silentReply
          ? "SILENT: nothing posted to the group."
          : finalText.slice(0, 500);
    const status: TaskRunStatus = runError ? "error" : held ? "held" : "ok";

    // Quiet-by-default: neither tick nor the wake child auto-posts the
    // harness reply to Telegram. The agent calls `phantombot notify` from
    // inside the prompt if it wants the user to see something. `delivered`
    // is recorded false for back-compat with the task_runs schema; it no
    // longer corresponds to a tick-side delivery decision.
    taskStore.logRun({
      taskId: task.id,
      firedAt: now,
      status,
      exitCode,
      outputExcerpt,
      delivered: false,
    });

    // A HELD fire is still a consumed fire: the schedule advances (a one-off
    // deactivates) exactly as for a run. Leaving it due would re-judge and
    // re-notify the owner every minute for the same content; what happens
    // next is the owner's call, from their own trusted turn.
    //
    // Record BEFORE releasing the claim: if the child dies between the two,
    // the next tick finds the task no longer due (recordRun advanced it /
    // deactivated the one-off) and only the claim needs sweeping — the
    // reverse order would let a crash re-fire a completed run.
    if (isReview) {
      // A held review never reached the agent, so there is no decision to
      // read — and the hold notice must never be parsed as one. Keep.
      const decision = held ? "keep" : parseReviewDecision(finalText);
      log.info("tick: review decision", {
        id: task.id,
        decision,
        replyChars: finalText.length,
      });
      taskStore.recordReview(task.id, decision, now);
    } else {
      taskStore.recordRun(task.id, now);
    }
    taskStore.releaseClaim(task.id);

    // A group-bound task posts its fire's final text into the group it is
    // bound to — that is the loop's report, where the work was asked for.
    // Silent by construction: no "@" is added, so no teammate is woken and
    // none of the phantom handoff budget is spent. A held or failed fire has
    // nothing to say and posts nothing (its task_runs row carries the reason).
    // A self-review fire is not a report — never post KEEP/STOP/MODIFY into
    // the group.
    if (!isReview && task.deliverTo !== undefined && status === "ok" && finalText.trim().length > 0) {
      const delivery = await (input.postGroup ?? postGroupMessage)({
        config: await effectiveConfigFor(task.persona),
        persona: task.persona,
        conversation: task.deliverTo,
        text: finalText,
      });
      if (delivery.ok) {
        log.info("tick: group delivery posted", {
          taskId: task.id,
          delivery: delivery.conversation,
          members: delivery.members,
          chars: finalText.length,
        });
      } else {
        log.warn("tick: group delivery failed", {
          taskId: task.id,
          delivery: task.deliverTo,
          reason: delivery.reason,
          error: redactForLog(delivery.error),
        });
        // The group is gone (deleted, or we were removed while the wake ran):
        // stop the loop rather than reporting into the void every 10 minutes.
        if (delivery.reason === "left" || delivery.reason === "unknown-group" || delivery.reason === "bad-conversation") {
          taskStore.deactivateWithReason(
            task.id,
            `group task stopped: ${delivery.error}`,
            now,
          );
        }
      }
    }

    out.write(
      `tick: task ${task.id} done (${finalText.length} chars, ${status})\n`,
    );
    return runError ? 1 : 0;
  } finally {
    if (!input.taskStore) taskStore.close();
    if (!input.memory) await memory.close();
  }
}

/**
 * The argv that re-invokes THIS phantombot for a wake child. Compiled
 * binary: the binary itself. From source (`bun src/index.ts`): the bun
 * runtime re-running this checkout's entry point — same shape
 * `embeddedPiCommand` uses for the embedded pi engine.
 */
function tickSelfCommand(): { cmd: string; args: string[] } {
  if (isCompiledBinary()) return { cmd: process.execPath, args: ["tick"] };
  return {
    cmd: process.execPath,
    args: [resolve(import.meta.dir, "..", "index.ts"), "tick"],
  };
}

/**
 * Environment for the wake child: the parent's env with every key THIS
 * process injected from a VAULT scrubbed, plus the TASK persona's identity.
 *
 * The tick parent's env carries the startup persona's vault secrets
 * (injected by the index.ts bootstrap, tracked by vaultEnvTracking). The
 * child is a full CLI invocation that bootstraps the TASK persona's vault
 * itself — but `loadVaultIntoEnv`'s sticky rule ("a key already in the
 * environment at boot wins") means an inherited foreign-persona secret would
 * SHADOW the task persona's own value and leak into its harness spawns.
 * Scrubbing the tracked keys here gives the child clean provenance: it boots
 * with host-wide env only, and its own bootstrap injects exactly its
 * persona's secrets.
 */
function wakeChildEnv(persona: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...NON_INTERACTIVE_ENV, ...process.env };
  for (const key of vaultTrackedKeys()) delete env[key];
  env.PHANTOMBOT_PERSONA = persona;
  return env;
}

/**
 * Whether the scoped (`systemd-run --user --scope`) wake path applies at all:
 * Linux AND a systemd boot (`/run/systemd/system` exists — nightlyTrigger
 * probes boot state the same way). On a Linux host with no systemd boot
 * (OpenRC, Alpine, a container, WSL without systemd) there is no tick unit
 * whose control group could kill a plain child, so the plain detached
 * fallback is safe there — refusing would regress hosts that worked before
 * (issue #672 review blocker). The user-bus probe itself
 * ({@link userBusAvailable}) is done per dispatch.
 */
function systemdScopeAvailable(systemdBooted: boolean): boolean {
  return process.platform === "linux" && systemdBooted;
}

/**
 * Whether THIS process runs inside a systemd unit: systemd sets
 * `INVOCATION_ID` for every unit process and nothing else sets it. A tick
 * driven interactively or by cron on a systemd host is not in a unit, so a
 * plain detached wake child there has no control group waiting to kill it
 * when the parent exits — the scoped path (and its bus requirement) is only
 * mandatory for ticks inside the tick unit.
 */
function runningInsideUnit(): boolean {
  return Boolean(process.env.INVOCATION_ID);
}

/**
 * Minimal spawn shape for the {@link spawnWakeChild} seam: the real `spawn`
 * satisfies it, and tests substitute a fake child without dragging in the
 * full ChildProcess surface.
 */
type WakeSpawn = (
  cmd: string,
  args?: readonly string[],
  opts?: SpawnOptions,
) => {
  pid?: number;
  on(ev: string, cb: (arg?: unknown) => void): unknown;
  unref(): void;
};

/**
 * Dispatch one agent wake as a DETACHED child process (issue #631).
 *
 * The child is `phantombot tick --run-task <id>` with PHANTOMBOT_PERSONA set
 * to the task's persona, so its index.ts bootstrap injects the TASK persona's
 * vault. The parent does not wait for it — the tick process exits right
 * after dispatch, which is the entire point.
 *
 * On Linux the child launches through `systemd-run --user --scope --collect`
 * so it lives in its own TRANSIENT scope cgroup. A plain child of the tick
 * oneshot would be killed by systemd the moment the tick unit deactivates
 * (KillMode=control-group is the default) — exactly when the parent exits.
 * On launchd, Windows and non-systemd Linux a plain detached spawn survives
 * its parent, so that is the fallback there. When the tick runs INSIDE the
 * tick unit and the user bus is missing the dispatch is REFUSED (#672): a
 * plain child would be killed with the unit, so claiming then spawning
 * would only burn the wake.
 */
export async function spawnWakeChild(
  task: Task,
  opts: {
    err: WriteSink;
    taskStore: TaskStore;
    /** Test seams — default to the real spawn and bus probe. */
    spawnFn?: WakeSpawn;
    userBus?: boolean;
    /** Test seams — default to the real boot/unit probes. */
    systemdBooted?: boolean;
    inUnit?: boolean;
    /**
     * Set by runTick so a no-linger host logs the no-bus refusal IN FULL
     * once per tick instead of once per due task (issue #672 review).
     */
    refusalDedupe?: { logged: boolean };
    /** Test seam for the scope-exit dispatch-window check. */
    now?: () => number;
  },
): Promise<void> {
  const self = tickSelfCommand();
  const args = [...self.args, "--run-task", String(task.id)];
  const env = wakeChildEnv(task.persona);
  const doSpawn = opts.spawnFn ?? spawn;
  const busOk = opts.userBus ?? userBusAvailable();
  const systemdBooted =
    opts.systemdBooted ??
    (process.platform === "linux" && existsSync("/run/systemd/system"));
  const inUnit = opts.inUnit ?? runningInsideUnit();

  // Async dispatch-failure handlers fire AFTER runTick's finally has closed
  // the task store (#671) — every store touch below must check isClosed
  // first. A skipped adoption just leaves the claim pointing at the (now
  // dead) dispatcher's pid; the next tick's stale sweep releases it.
  const storeOpen = (): boolean => !opts.taskStore.isClosed;

  // stdio inherit: the child's structured logs (wake lifecycle, task throws)
  // land wherever the tick unit's stdout/stderr goes — the journal on
  // systemd, the plist's StandardErrorPath on launchd. A wake that dies
  // silently is exactly what #631 is trying to make impossible.
  const spawnOpts = {
    env,
    stdio: "inherit" as const,
    detached: true,
    windowsHide: true,
  };

  // CLAIM ADOPTION — the no-double-fire half of claim-then-dispatch. The
  // claim was taken under THIS process's pid during selection, but this
  // process exits right after dispatching. Left that way, the next tick's
  // stale-claim sweep would probe a dead pid, release the claim and
  // re-dispatch a wake whose real runner is still alive — a double fire
  // every tick interval for the whole run. Re-point the claim at the
  // spawned child's pid (the systemd-run supervisor when scoped: it lives
  // exactly as long as the scope it guards), so claim liveness tracks the
  // RUNNER, not the dispatcher. The wake child re-adopts its own pid once
  // booted (runTaskWake), closing the exec-handoff window.
  const adopt = (pid: number | undefined): void => {
    if (typeof pid === "number" && pid > 0) {
      opts.taskStore.adoptClaimPid(task.id, pid);
    }
  };

  let retriedPlain = false;
  const spawnPlain = (): void => {
    retriedPlain = true;
    const plain = doSpawn(self.cmd, args, spawnOpts);
    plain.on("error", (e2: unknown) => {
      // The claim stays held by THIS (now exiting) process's pid — the
      // next tick's stale-claim sweep releases it and re-dispatches.
      log.error("tick: wake child spawn failed — will retry next tick", {
        taskId: task.id,
        persona: task.persona,
        error: (e2 as Error).message,
      });
    });
    adopt(plain.pid);
    plain.unref();
    log.info("tick: wake child dispatched", {
      taskId: task.id,
      persona: task.persona,
      scoped: false,
    });
  };

  if (!systemdScopeAvailable(systemdBooted)) {
    // launchd, Windows, non-systemd Linux: a plain detached spawn survives
    // its parent, so that is the launch there.
    spawnPlain();
    return;
  }
  if (!inUnit) {
    // systemd-booted, but this tick is not running inside a unit (systemd
    // sets INVOCATION_ID only for unit processes — this is an interactive
    // or cron run): no unit's control group will reap a plain child when
    // the parent exits, so the plain detached spawn is safe.
    spawnPlain();
    return;
  }

  // #672 preflight: with no user bus, `systemd-run --user` is guaranteed to
  // fail and the old plain-child fallback was guaranteed to be killed with
  // the tick unit (KillMode=control-group) — dispatching would only burn
  // the claim and lose the wake in a silent loop. Refuse loudly instead:
  // the task stays due and active, and the tick reports why it held back.
  // The first refusal per tick carries the hint; later ones stay one line
  // so a no-linger host's journal stays readable (issue #672 review).
  if (!busOk) {
    const firstRefusal = !opts.refusalDedupe?.logged;
    if (opts.refusalDedupe) opts.refusalDedupe.logged = true;
    if (firstRefusal) {
      log.error("tick: no systemd user bus — agent wake NOT dispatched", {
        taskId: task.id,
        persona: task.persona,
        hint: "run `loginctl enable-linger <user>` so `systemd-run --user` has a bus",
      });
      opts.err.write(
        `tick: task ${task.id} (${task.persona}) NOT dispatched — no systemd user bus for this account; ` +
          "run `loginctl enable-linger <user>` (doctor surfaces this too)\n",
      );
    } else {
      opts.err.write(
        `tick: task ${task.id} (${task.persona}) NOT dispatched — no systemd user bus (same cause as above)\n`,
      );
    }
    if (storeOpen()) opts.taskStore.releaseClaim(task.id);
    return;
  }

  const now = opts.now ?? Date.now;
  const spawnedAt = now();
  const child = doSpawn(
    "systemd-run",
    [
      "--user",
      "--scope",
      "--collect",
      `--unit=phantombot-wake-${task.id}-${Date.now()}`,
      self.cmd,
      ...args,
    ],
    spawnOpts,
  );
  child.on("error", (e: unknown) => {
    // systemd-run itself failed to start (missing binary). Retry once as a
    // plain detached child: without systemd-run there is no tick unit to be
    // killed with, so a plain spawn at least runs until the parent exits.
    if (retriedPlain) return;
    log.warn("tick: scoped wake spawn failed — retrying as plain child", {
      taskId: task.id,
      persona: task.persona,
      error: (e as Error).message,
    });
    spawnPlain();
  });
  child.on("exit", (code) => {
    // systemd-run SPAWNED but the scope never materialised (no user bus,
    // transient unit refused): it exits non-zero within about a second.
    // Do NOT fall back to a plain child here — under the tick oneshot it
    // would be killed with the unit's control group before it can bootstrap
    // (#672), losing the wake in a silent re-dispatch loop. Refuse loudly
    // instead: the claim is released and the task stays due so the next
    // tick (or the operator, via doctor) sees the same condition.
    if (retriedPlain || code === 0 || code === null) return;
    // A scope that DID materialise can also exit non-zero later — the wake
    // itself failing while this tick is still dispatching a later task. An
    // exit within ~2s of spawn means the scope never materialised; past
    // that window the exit is the wake's own outcome and its child has
    // already logged it — do not mislabel it as a refused dispatch.
    if (now() - spawnedAt > 2000) {
      log.warn(
        "tick: systemd-run scope exited non-zero after the dispatch window — treating it as the wake's own exit",
        { taskId: task.id, persona: task.persona, exitCode: code },
      );
      return;
    }
    log.error(
      "tick: systemd-run scope exited early — agent wake NOT dispatched",
      {
        taskId: task.id,
        persona: task.persona,
        exitCode: code,
        hint: "run `loginctl enable-linger <user>` so `systemd-run --user` has a bus",
      },
    );
    opts.err.write(
      `tick: task ${task.id} (${task.persona}) NOT dispatched — systemd-run scope exited early (code ${code}); ` +
        "run `loginctl enable-linger <user>`\n",
    );
    if (storeOpen()) opts.taskStore.releaseClaim(task.id);
  });
  adopt(child.pid);
  child.unref();
  log.info("tick: wake child dispatched", {
    taskId: task.id,
    persona: task.persona,
    scoped: true,
  });
}
function unrefTimer(t: ReturnType<typeof setTimeout>): void {
  if (typeof (t as { unref?: () => void }).unref === "function") {
    (t as { unref: () => void }).unref();
  }
}

async function runCommandTask(
  command: string,
  opts: { timeoutMs: number; cwd: string; env: NodeJS.ProcessEnv },
): Promise<{ exitCode: number; output: string }> {
  return await new Promise((resolve) => {
    let settled = false;
    let timer: ReturnType<typeof setTimeout>;
    const finish = (result: { exitCode: number; output: string }) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(result);
    };
    const child = spawn(command, {
      shell: true,
      cwd: opts.cwd,
      env: opts.env,
      stdio: ["ignore", "pipe", "pipe"],
      // Put the subshell in its own process group on POSIX so timeouts kill
      // the entire descendant tree (e.g. commands spawned by sh -c).
      detached: process.platform !== "win32",
      // With shell:true Windows spawns cmd.exe, which pops a visible console
      // window per command task. Suppress it (issue #271); no-op on POSIX.
      windowsHide: true,
    });

    let output = "";
    const append = (chunk: Buffer) => {
      output = appendCommandOutput(output, chunk.toString());
    };
    child.stdout.on("data", append);
    child.stderr.on("data", append);
    timer = setTimeout(() => {
      if (typeof child.pid === "number" && child.pid > 0) {
        const pgid = child.pid;
        signalProcessGroup(pgid, "SIGTERM");
        // Escalate to SIGKILL after 3s to reap any SIGTERM-resistant processes
        // in the process group. Unref'd so it never stalls tick exit on its own;
        // signalProcessGroup swallows ESRCH if the group is already dead.
        unrefTimer(
          setTimeout(() => {
            signalProcessGroup(pgid, "SIGKILL");
          }, 3000),
        );
      } else {
        child.kill("SIGTERM");
      }
      output = appendCommandOutput(output, "\nERROR: command timed out");
      finish({ exitCode: 124, output });
    }, opts.timeoutMs);
    child.on("close", (code, signal) => {
      if (signal) {
        finish({
          exitCode: 128,
          output: appendCommandOutput(output, `\nterminated by ${signal}`),
        });
      } else {
        finish({ exitCode: code ?? 0, output });
      }
    });
    child.on("error", (e) => {
      finish({ exitCode: 1, output: e.message });
    });
  });
}

/**
 * Build the minimal environment for a command-backed task, resolving each
 * `--secret NAME` from the TASK'S OWN persona vault (#452).
 *
 * `process.env` is the wrong source here. One tick process runs tasks for
 * EVERY persona, but only the startup persona's vault was injected into the
 * ambient environment — so reading `process.env[name]` hands persona B's
 * poller either persona A's credential or nothing. Both are wrong, and the
 * first is worse: it is a silent cross-persona credential leak.
 *
 * The `process.env` fallback survives, but narrowed: only for names that were
 * NOT vault-injected by this process. Those are genuinely host-wide (a shell
 * export, a systemd `Environment=`) and belong to no persona; a vault-injected
 * name belongs to exactly one, and must not stand in for another's.
 */
async function buildCommandEnv(
  config: Config,
  persona: string,
  secretNames: string[],
): Promise<NodeJS.ProcessEnv> {
  const allowlist = [
    "HOME",
    "PATH",
    "SHELL",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
  ];
  // Windows-only additions (issue #270): without USERPROFILE the spawned
  // process's os.homedir() — and therefore every home-relative config/state
  // path phantombot reads (voice config.toml, personas, .env) — resolves to a
  // DIFFERENT location than the one the wizard wrote to, so voice/memory look
  // "not configured". APPDATA/LOCALAPPDATA back the same home-relative stores;
  // SystemRoot + ComSpec are required for cmd.exe (shell:true) and most Windows
  // binaries to launch at all; PATHEXT lets bare command names resolve their
  // .cmd/.exe form. All are harmless no-ops when absent (POSIX).
  if (process.platform === "win32") {
    allowlist.push(
      "USERPROFILE",
      "APPDATA",
      "LOCALAPPDATA",
      "SystemRoot",
      "SystemDrive",
      "ComSpec",
      "PATHEXT",
      "Path",
    );
  }
  const env: NodeJS.ProcessEnv = {
    ...NON_INTERACTIVE_ENV,
  };
  for (const name of allowlist) {
    if (process.env[name] !== undefined) env[name] = process.env[name];
  }
  // #505 — the command MUST know which persona owns it.
  //
  // A command task is per-persona, exactly like an agent-backed one, and the
  // documented contract tells the checker to shell back into `phantombot`
  // (`ask`, `notify`, `mcp call`, `memory ...`). Those commands resolve their
  // persona through `resolvePersona`: --persona, then PHANTOMBOT_PERSONA, then
  // the HOST DEFAULT. With no PHANTOMBOT_PERSONA in this minimal env, every
  // poller silently fell through to the default persona — reading another
  // persona's vault, memory and MCP registry. That is a correctness bug, not
  // an ergonomic one, and its quiet form (an empty registry behind a stale
  // default) is what silently stopped email triage for ~200 fires.
  //
  // Set AFTER the allowlist copy so the owning persona always wins over an
  // ambient PHANTOMBOT_PERSONA inherited by the tick process itself.
  env.PHANTOMBOT_PERSONA = persona;
  // Marks the env as a poller's: `task add --trusted` refuses it, so content a
  // checker read (an email, a webhook) can never become a trusted wake.
  env[COMMAND_TASK_ENV_VAR] = "1";
  if (env.PATH === undefined && process.platform !== "win32") {
    env.PATH = "/usr/local/bin:/usr/bin:/bin";
  }
  for (const name of secretNames) {
    const fromVault = await getPersonaSecretStrict(config, name, persona);
    if (fromVault !== undefined) {
      env[name] = fromVault;
      continue;
    }
    // Not in this persona's vault. Ambient host values are still fair game,
    // as is a key injected from THIS persona's own vault (a same-persona open
    // blip leaves it in place); another persona's vault value is not.
    const ambient = process.env[name];
    if (ambient !== undefined && ambientEnvKeyAllowed(config, name, persona)) {
      env[name] = ambient;
    }
  }
  return env;
}

function appendCommandOutput(current: string, next: string): string {
  const combined = current + next;
  if (combined.length <= 4000) return combined;
  return `${combined.slice(0, 1900)}\n... output truncated ...\n${combined.slice(-1900)}`;
}

function logBackgroundWakeChunk(
  task: Task,
  conversation: string,
  chunk: HarnessChunk,
): void {
  const fields = {
    taskId: task.id,
    description: task.description,
    persona: task.persona,
    conversation,
    chunkType: chunk.type,
  };

  if (chunk.type === "text") {
    log.info("tick: background wake stream", {
      ...fields,
      chars: chunk.text.length,
      ...previewForLog(chunk.text),
    });
    return;
  }

  if (chunk.type === "replay") {
    // Narration-decay replay (issue #551): model reasoning — redact the
    // preview so nothing lands in persisted logs.
    log.info("tick: background wake stream", {
      ...fields,
      chars: chunk.note.length,
      preview: "(reasoning replay — redacted)",
      truncated: false,
    });
    return;
  }

  if (chunk.type === "progress") {
    log.info("tick: background wake stream", {
      ...fields,
      chars: chunk.note.length,
      ...previewForLog(chunk.note),
    });
    return;
  }

  if (chunk.type === "done") {
    log.info("tick: background wake stream", {
      ...fields,
      chars: chunk.finalText.length,
      ...previewForLog(chunk.finalText),
      meta: chunk.meta,
    });
    return;
  }

  if (chunk.type === "error") {
    log.warn("tick: background wake stream", {
      ...fields,
      recoverable: chunk.recoverable,
      httpStatus: chunk.httpStatus,
      chars: chunk.error.length,
      ...previewForLog(chunk.error),
    });
    return;
  }

  log.debug("tick: background wake stream", fields);
}

export function previewForLog(text: string): {
  preview: string;
  truncated: boolean;
} {
  const redacted = redactForLog(text);
  return {
    preview: redacted.slice(0, WAKE_STREAM_PREVIEW_CHARS),
    truncated: redacted.length > WAKE_STREAM_PREVIEW_CHARS,
  };
}

/**
 * Soft self-policing nudge appended to the prompt of every recurring,
 * forever-running fire (i.e. recurring tasks with no expiry set).
 *
 * Recurring tasks with an explicit expiry (--until/--count/--for) skip
 * this — the user has already set an end. One-offs skip it — they
 * delete themselves. Reviews skip it — `buildReviewPrompt` does its
 * own thing.
 *
 * The nudge is short, factual, and ends with the exact cancel command.
 * The aim is that even a small model notices the line and acts on it
 * when the task is genuinely no longer useful, without us having to
 * hard-stop everything that doesn't have a calendar end-date.
 *
 * Exported for testing.
 */
export function appendHygieneFooter(task: Task): string {
  if (task.oneOff) return task.prompt;
  const hasExpiry = task.expiresAt !== undefined || task.maxRuns !== undefined;
  if (hasExpiry) return task.prompt;
  return (
    task.prompt +
    `\n\n---\n` +
    `Task hygiene: this is recurring task #${task.id} ("${task.description}"), ` +
    `schedule \`${task.schedule}\`, has fired ${task.runCount} time(s) so far, no expiry set.\n` +
    `After completing the work above, briefly ask yourself: is this task still useful? ` +
    `If not, run \`phantombot task cancel ${task.id}\` to retire it. ` +
    `If yes, ignore this footer and continue.`
  );
}

/**
 * The self-review prompt fired when a task's next_review_at has passed.
 * The agent is expected to reply starting with KEEP, STOP, or MODIFY
 * (a literal sentinel — same contract style as `notify` rules).
 *
 * KEEP  → next review interval doubles.
 * STOP  → task deactivates; the agent should also call
 *         `phantombot notify --message "..."` to tell the user.
 * MODIFY → agent should call `phantombot notify` with a proposed change
 *         and then `phantombot task cancel <id>` + `task add ...` once
 *         the user confirms. We treat MODIFY same as KEEP at the store
 *         level (the agent owns the reshape).
 */
function buildReviewPrompt(t: Task): string {
  return (
    `Self-review of scheduled task #${t.id}: "${t.description}".\n` +
    `\n` +
    `You scheduled this on ${t.createdAt.toISOString()}. It has run ${t.runCount} times. ` +
    (t.schedule ? `Schedule: ${t.schedule}.\n` : `Type: one-off.\n`) +
    `Original prompt:\n  ${t.prompt}\n` +
    `\n` +
    `Looking at recent memory + this task's recent run history, decide:\n` +
    `- Begin your reply with one of: KEEP / STOP / MODIFY\n` +
    `- KEEP: leave the task as-is (next review will fire later).\n` +
    `- STOP: deactivate the task. Briefly say why, then call ` +
    `\`phantombot notify --message "..."\` to tell the user.\n` +
    `- MODIFY: call \`phantombot notify\` to propose a change to the user. ` +
    `If they confirm, run \`phantombot task cancel ${t.id}\` then \`phantombot task add\` with the new shape.\n`
  );
}

function parseReviewDecision(reply: string): "keep" | "stop" {
  // Default to KEEP — we err on the side of leaving the user's task in
  // place if the agent's reply is ambiguous. STOP requires an explicit
  // sentinel.
  const trimmed = reply.trimStart().toUpperCase();
  if (trimmed.startsWith("STOP")) return "stop";
  return "keep";
}


export default defineCommand({
  meta: {
    name: "tick",
    description:
      "Fire the scheduled tasks that are due. Runs every minute; safe to run by hand.",
  },
  args: {
    "run-task": {
      type: "string",
      description:
        "INTERNAL (issue #631): run one already-claimed task in this process. Tick dispatches agent wakes as detached children with this flag; it is not for interactive use.",
    },
  },
  async run(ctx) {
    const runTaskArg = ctx.args["run-task"];
    if (runTaskArg !== undefined) {
      const id = Number(runTaskArg);
      if (!Number.isInteger(id) || id <= 0) {
        process.stderr.write(
          "phantombot tick: --run-task needs a numeric task id\n",
        );
        process.exitCode = 2;
        return;
      }
      process.exitCode = await runTaskWake(id);
      return;
    }
    process.exitCode = await runTick();
  },
});
