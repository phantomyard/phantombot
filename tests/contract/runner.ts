/**
 * Contract tests: the behaviour of a phantombot command, judged from the
 * OUTSIDE (app/PLAN.md, S2+).
 *
 * Every case runs a real binary — the TypeScript engine (`bun src/index.ts`),
 * the packaged `phantomyard-ai`, or the Rust engine alone — against a
 * throwaway home, and records what anyone else could observe: exit code,
 * stdout, stderr, and the files left in the engine's state directories. The
 * expectations are RECORDED from the TypeScript engine (`--record`) and
 * checked in; a Rust port takes over an area only when the same cases give
 * the same answers on every build.
 *
 * `--alt` runs every other step on a second binary, so a claim one engine
 * makes is read, judged and released by the other: the two share these files
 * on a real machine, which is the contract that matters most.
 *
 * What is normalised, so the comparison is about behaviour and not the run:
 * the home path (`<HOME>`), ISO timestamps (`<TIME>`), pids and start tokens,
 * guard-ticket UUIDs, and the `error` text of a log line (Node's and Rust's
 * I/O messages differ). Log lines are kept only for the area under test
 * (`logPrefix`): the TypeScript CLI's own start-up noise is not part of any
 * command's contract.
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { processStartToken } from "../../src/lib/processLiveness.ts";

export interface Impl {
  /** argv prefix, e.g. ["bun", "src/index.ts"] or ["/path/phantomyard-ai"]. */
  argv: string[];
  env?: Record<string, string>;
}

export interface Ctx {
  home: string;
  stateDir: string;
  lockDir: string;
  turnDir: string;
  /** Absolute path of a named workspace under the home. */
  ws: (label: string) => string;
  /** Lock file name for a named workspace, as the engine derives it. */
  lockName: (label: string) => string;
  write: (dir: string, name: string, body: string) => void;
  seedLock: (label: string, fields?: Record<string, unknown>, agoMs?: number) => void;
  seedTurn: (id: string, state: "running" | "finished" | "dead" | "expired") => void;
  seedTicket: (label: string, owner: "live" | "dead" | "none" | "none-old") => void;
  iso: (agoMs: number) => string;
}

export interface Step {
  args: (ctx: Ctx) => string[];
  /** Extra env; `<HOME>` in a value is replaced by the case's home. */
  env?: Record<string, string>;
  /** Working directory, relative to the home. */
  cwd?: string;
  /** Piped to the command's stdin (default: no stdin at all, /dev/null). */
  stdin?: string;
  /**
   * Assert on the raw (pre-normalisation) output: true requires ANSI SGR
   * colour bytes, false requires none. The runner strips ANSI before the
   * comparison so platform colour cannot break a golden, which would leave
   * colour behaviour untested without this.
   */
  color?: boolean;
}

export interface Case {
  name: string;
  /** Needs POSIX permissions (a read-only directory). */
  posixOnly?: boolean;
  /** Needs a Unix shell and signals (skipped on Windows only). */
  unixOnly?: boolean;
  /**
   * The Rust side deliberately hands this case to TypeScript (a write or a
   * warning only TypeScript does). Skipped against the bare Rust engine
   * (`phantomyard-native`, which has no TypeScript to hand it to); still run
   * against TypeScript and every packaged app, which proves the hand-over.
   */
  fallback?: boolean;
  /**
   * The engine's own answer, with no app front door in front of it. A bare
   * `--help`/`-h` is answered by the packaged app itself: `phantomyard-ai
   * --help` prints the app header before running the engine's `--help`
   * (app/src-tauri/src/front.rs, asserted by the S1 front-door step in
   * ci.yml). Skipped whenever an impl is the packaged app; `ts` and
   * `phantomyard-native` still run it.
   */
  engineOnly?: boolean;
  setup?: (ctx: Ctx) => void;
  /** Runs after the steps and the snapshot, even when a step threw. */
  teardown?: (ctx: Ctx) => void;
  steps: Step[];
}

export interface StepResult {
  exit: number | null;
  stdout: string;
  stderr: string;
}

export interface CaseResult {
  steps: StepResult[];
  files: Record<string, string[]>;
}

export interface Suite {
  area: string;
  /**
   * The R area name the front door opens for this suite
   * (`PHANTOMYARD_CONTRACT_ROUTE`). Defaults to `area`: R1-R8 code is not
   * routed until R9 (app/PLAN.md), so the runner is the only caller that
   * turns it on. A suite covering one R area's writes next to an
   * always-live suite names the R area here.
   */
  route?: string;
  /** Only log lines whose msg starts with this are part of the contract. */
  logPrefix: string;
  cases: Case[];
  /** What the area leaves on disk after a case (default: workspace locks and turns). */
  files?: (ctx: Ctx) => Record<string, string[]>;
  /** Extra normalisation of stdout/stderr text, after the common one. */
  normText?: (text: string, ctx: Ctx) => string;
}

const ISO = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z/g;
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;

/** A pid that is certainly not running: a child that has already exited. */
function deadPid(): number {
  const r = spawnSync(process.execPath, ["-e", ""], { stdio: "ignore" });
  if (!r.pid) throw new Error("could not spawn a short-lived child");
  return r.pid;
}

function makeCtx(home: string): Ctx {
  const stateDir = join(home, "state");
  const lockDir = join(stateDir, "phantombot", "workspaces");
  const turnDir = join(stateDir, "phantombot", "turns");
  const ws = (label: string) => join(home, "ws", label);
  const lockName = (label: string) =>
    `${createHash("sha256").update(resolve(ws(label))).digest("hex").slice(0, 32)}.json`;
  const iso = (agoMs: number) => new Date(Date.now() - agoMs).toISOString();
  const write = (dir: string, name: string, body: string) => {
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, name), body, "utf8");
  };
  const me = () => {
    const start = processStartToken(process.pid);
    return start === null ? { pid: process.pid } : { pid: process.pid, pid_start: start };
  };
  return {
    home,
    stateDir,
    lockDir,
    turnDir,
    ws,
    lockName,
    iso,
    write,
    seedLock(label, fields = {}, agoMs = 60_000) {
      const record = {
        workspace: resolve(ws(label)),
        persona: "kai",
        conversation: "phantomchat:dm:seed",
        pid: deadPid(),
        acquired_at: iso(agoMs),
        ...fields,
      };
      write(lockDir, lockName(label), JSON.stringify(record));
    },
    seedTurn(id, state) {
      const base = { id, persona: "kai", conversation: "phantomchat:dm:seed", origin: "channel" };
      const record =
        state === "running"
          ? { ...base, ...me(), started_at: iso(60_000) }
          : state === "finished"
            ? { ...base, ...me(), started_at: iso(120_000), finished_at: iso(60_000), status: "succeeded" }
            : state === "dead"
              ? { ...base, pid: deadPid(), started_at: iso(60_000) }
              : { ...base, pid: deadPid(), started_at: iso(3 * 3600_000) };
      write(turnDir, `${id}.json`, JSON.stringify(record));
    },
    seedTicket(label, owner) {
      const n = { live: 1, dead: 2, none: 3, "none-old": 4 }[owner];
      const name = `${lockName(label)}.guard.00000000-0000-4000-8000-00000000000${n}`;
      const body =
        owner === "live"
          ? JSON.stringify({ token: "seed", ...me(), at: iso(0) })
          : owner === "dead"
            ? JSON.stringify({ token: "seed", pid: deadPid(), at: iso(0) })
            : "not a ticket";
      write(lockDir, name, body);
      if (owner === "none-old") {
        const old = new Date(Date.now() - 120_000);
        utimesSync(join(lockDir, name), old, old);
      }
    },
  };
}

/** Variables a child needs to run at all; nothing phantombot-specific leaks in. */
const PASS_ENV = [
  "PATH",
  "SYSTEMROOT",
  "WINDIR",
  "COMSPEC",
  "PATHEXT",
  "SYSTEMDRIVE",
  "PSMODULEPATH",
  // Windows: what any real session has, and PowerShell (the start-token
  // probe once wmic is gone) expects.
  "PROGRAMFILES",
  "PROGRAMFILES(X86)",
  "PROGRAMW6432",
  "PROGRAMDATA",
  "COMMONPROGRAMFILES",
  "USERNAME",
  "USERDOMAIN",
  "COMPUTERNAME",
  // Passed through, not faked: no workspace command writes there, and an
  // empty LOCALAPPDATA leaves PowerShell without its module cache, which
  // pushes its start-token probe past the 3 s budget.
  "APPDATA",
  "LOCALAPPDATA",
  "PROCESSOR_ARCHITECTURE",
  "PROCESSOR_IDENTIFIER",
  "NUMBER_OF_PROCESSORS",
  "OS",
];

/**
 * Run the TypeScript engine of this tree in a case's home, with a step's
 * environment, from a `setup`: state a case starts from that only the engine
 * itself can produce (a search index it has refreshed). Throws on a non-zero
 * exit, so a broken setup cannot pass as a recorded answer.
 */
export function runTs(ctx: Ctx, args: string[], env: Record<string, string> = {}): string {
  const impl: Impl = { argv: [process.execPath, join(import.meta.dir, "..", "..", "src", "index.ts")] };
  const r = spawnSync(impl.argv[0]!, [...impl.argv.slice(1), ...args], {
    cwd: ctx.home,
    env: childEnv(ctx, impl, { args: () => args, env }),
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 120_000,
    windowsHide: true,
  });
  if (r.error) throw r.error;
  if (r.status !== 0) throw new Error(`setup: ${args.join(" ")} exited ${r.status}: ${r.stderr}`);
  return r.stdout;
}

function childEnv(ctx: Ctx, impl: Impl, step: Step): Record<string, string> {
  const env: Record<string, string> = {};
  // By the name the parent really has: Windows env names are case-insensitive,
  // so PATH and Path are one variable and must not be passed twice.
  const wanted = new Set(PASS_ENV.map((k) => k.toUpperCase()));
  for (const [k, v] of Object.entries(process.env)) {
    if (v !== undefined && wanted.has(k.toUpperCase())) env[k] = v;
  }
  const tmp = join(ctx.home, "tmp");
  mkdirSync(tmp, { recursive: true });
  Object.assign(env, {
    HOME: ctx.home,
    USERPROFILE: ctx.home,
    XDG_CONFIG_HOME: join(ctx.home, "config"),
    XDG_DATA_HOME: join(ctx.home, "data"),
    XDG_STATE_HOME: ctx.stateDir,
    XDG_CACHE_HOME: join(ctx.home, "cache"),
    TMPDIR: tmp,
    TEMP: tmp,
    TMP: tmp,
    PHANTOMBOT_LOG_LEVEL: "debug",
    ...impl.env,
    // `<HOME>` in a step's env is this case's home.
    ...Object.fromEntries(Object.entries(step.env ?? {}).map(([k, v]) => [k, v.replaceAll("<HOME>", ctx.home)])),
  });
  return env;
}

/** The home and lock names in a path-ish string, separators as `/`. */
function normPath(v: string, ctx: Ctx): string {
  let out = v.split(ctx.home).join("<HOME>");
  for (const l of LABELS) out = out.split(ctx.lockName(l)).join(`lock:${l}.json`);
  return out.replaceAll("\\", "/");
}

// Colour bytes a terminal-aware CLI (clap on a Windows GitHub runner) emits;
// the same output is plain on Unix, so compare without them everywhere.
const ANSI = /\x1b\[[0-9;?]*[A-Za-z]/g;

function normText(text: string, ctx: Ctx, logPrefix: string): string {
  const homes = [ctx.home, ctx.home.replaceAll("\\", "/")];
  const lines: string[] = [];
  for (const line of text.replace(ANSI, "").replace(/\r\n/g, "\n").split("\n")) {
    let keep = line;
    if (line.startsWith("{")) {
      let parsed: Record<string, unknown> | undefined;
      try {
        parsed = JSON.parse(line);
      } catch {}
      if (parsed && typeof parsed.level === "string" && typeof parsed.msg === "string") {
        if (!parsed.msg.startsWith(logPrefix)) continue;
        const { ts: _ts, ...rest } = parsed;
        if ("error" in rest) rest.error = "<ERROR>";
        for (const [k, v] of Object.entries(rest)) {
          if (typeof v === "string") rest[k] = normPath(v, ctx);
        }
        lines.push(`[log] ${JSON.stringify(rest)}`.replace(ISO, "<TIME>"));
        continue;
      }
    }
    for (const h of homes) keep = keep.split(h).join("<HOME>");
    for (const l of LABELS) keep = keep.split(ctx.lockName(l)).join(`lock:${l}.json`);
    // JSON-escaped Windows paths inside log lines.
    keep = keep.split(JSON.stringify(ctx.home).slice(1, -1)).join("<HOME>");
    lines.push(keep.replace(ISO, "<TIME>"));
  }
  return lines.join("\n").replaceAll("\\", "/");
}

function normFileBody(body: string, ctx: Ctx): string {
  let parsed: unknown;
  try {
    parsed = JSON.parse(body);
  } catch {
    return `<raw> ${body}`;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return `<json> ${body}`;
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
    if (k === "pid" && typeof v === "number") out[k] = "<PID>";
    else if (k === "pid_start" && typeof v === "string") out[k] = "<START>";
    else if (k === "token" && typeof v === "string") out[k] = v === "seed" ? v : "<UUID>";
    else if (typeof v === "string")
      out[k] = v.split(ctx.home).join("<HOME>").replace(ISO, "<TIME>").replaceAll("\\", "/");
    else out[k] = v;
  }
  return JSON.stringify(out);
}

function snapshot(dir: string, ctx: Ctx, labels: string[]): string[] {
  let names: string[];
  try {
    names = readdirSync(dir);
  } catch {
    return [];
  }
  const byHash = new Map(labels.map((l) => [ctx.lockName(l), `lock:${l}.json`]));
  return names
    .map((name) => {
      let shown = name;
      for (const [hash, label] of byHash) {
        if (name.startsWith(hash)) shown = label + name.slice(hash.length);
      }
      shown = shown.replace(UUID, "<UUID>");
      let body: string;
      try {
        body = readFileSync(join(dir, name), "utf8");
      } catch {
        body = "<unreadable>";
      }
      return `${shown} ${normFileBody(body, ctx)}`;
    })
    .sort();
}

/** Workspace labels a case touches, for naming lock files in snapshots. */
const LABELS = ["a", "b", "c", "rel"];

export function runCase(suite: Suite, c: Case, impl: Impl, alt?: Impl): CaseResult {
  const norm = (text: string, ctx: Ctx) => {
    const t = normText(text, ctx, suite.logPrefix);
    return suite.normText ? suite.normText(t, ctx) : t;
  };
  const home = realpathSync.native(mkdtempSync(join(tmpdir(), "pb-contract-")));
  const ctx = makeCtx(home);
  let failed = true;
  try {
    mkdirSync(join(home, "ws", "rel"), { recursive: true });
    c.setup?.(ctx);
    const steps: StepResult[] = [];
    c.steps.forEach((step, i) => {
      const run = alt && i % 2 === 1 ? alt : impl;
      // The contract runner is the only caller that opens an R1-R8 area's
      // route (app/PLAN.md). The TypeScript engine ignores the variable.
      const routed: Impl = {
        argv: run.argv,
        env: { ...run.env, PHANTOMYARD_CONTRACT_ROUTE: suite.route ?? suite.area },
      };
      const [cmd, ...pre] = routed.argv;
      const r = spawnSync(cmd!, [...pre, ...step.args(ctx)], {
        cwd: step.cwd ? join(home, step.cwd) : home,
        env: childEnv(ctx, routed, step),
        encoding: "utf8",
        stdio: [step.stdin === undefined ? "ignore" : "pipe", "pipe", "pipe"],
        input: step.stdin,
        timeout: 120_000,
        windowsHide: true,
      });
      if (r.error) throw r.error;
      if (step.color !== undefined) {
        const hasColor = /\x1b\[[0-9;]*m/.test(r.stdout + r.stderr);
        if (hasColor !== step.color)
          throw new Error(
            `case "${c.name}" step ${i + 1}: expected ${step.color ? "ANSI colour" : "plain text"}, got ${hasColor ? "colour" : "no colour"}`,
          );
      }
      steps.push({
        exit: r.status,
        stdout: norm(r.stdout, ctx),
        stderr: norm(r.stderr, ctx),
      });
    });
    const result = {
      steps,
      files: suite.files
        ? suite.files(ctx)
        : {
            workspaces: snapshot(ctx.lockDir, ctx, LABELS),
            turns: snapshot(ctx.turnDir, ctx, LABELS),
          },
    };
    failed = false;
    return result;
  } finally {
    try {
      c.teardown?.(ctx);
    } catch {}
    try {
      chmodSync(ctx.lockDir, 0o755);
    } catch {}
    try {
      // Windows can hold a just-closed handle for a moment.
      rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
    } catch (e) {
      // Never let cleanup hide the case's own error.
      if (!failed) throw e;
    }
  }
}

/** The bare Rust engine (no TypeScript behind it). */
export function isBareNative(impl: Impl | undefined): boolean {
  const exe = impl?.argv[0];
  if (!exe) return false;
  return /^phantomyard-native(\.exe)?$/i.test(exe.split(/[\\/]/).pop() ?? "");
}

/** The packaged app, whose front door answers a bare `--help` itself. */
export function isPackagedApp(impl: Impl | undefined): boolean {
  const exe = impl?.argv[0];
  if (!exe) return false;
  return /^phantomyard-ai(\.exe)?$/i.test(exe.split(/[\\/]/).pop() ?? "");
}

/**
 * Cases that cannot run here: a read-only directory means nothing to root or
 * Windows, a `unixOnly` case needs a Unix shell, and a `fallback` case has no TypeScript to fall back to in the
 * bare Rust engine.
 */
export function skipped(c: Case, impl?: Impl, alt?: Impl): boolean {
  if (c.fallback && (isBareNative(impl) || isBareNative(alt))) return true;
  if (c.engineOnly && (isPackagedApp(impl) || isPackagedApp(alt))) return true;
  if (c.unixOnly && process.platform === "win32") return true;
  if (!c.posixOnly) return false;
  return process.platform === "win32" || process.getuid?.() === 0;
}
