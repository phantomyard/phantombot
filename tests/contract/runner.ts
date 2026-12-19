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

import { nativeWindowsStartToken, processStartToken } from "../../src/lib/processLiveness.ts";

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
  env?: Record<string, string>;
  /** Working directory, relative to the home. */
  cwd?: string;
}

export interface Case {
  name: string;
  /** Needs POSIX permissions (a read-only directory). */
  posixOnly?: boolean;
  setup?: (ctx: Ctx) => void;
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
  /** Only log lines whose msg starts with this are part of the contract. */
  logPrefix: string;
  cases: Case[];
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
 * Windows session variables beyond PASS_ENV. Candidates for what PowerShell's
 * CIM stack needs; reported by windowsProbeReport() before any join PASS_ENV.
 */
const WINDOWS_EXTRA_ENV = [
  "ALLUSERSPROFILE",
  "PUBLIC",
  "COMMONPROGRAMFILES(X86)",
  "COMMONPROGRAMW6432",
  "DRIVERDATA",
  "PROCESSOR_LEVEL",
  "PROCESSOR_REVISION",
];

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
    ...step.env,
  });
  return env;
}

/** The home and lock names in a path-ish string, separators as `/`. */
function normPath(v: string, ctx: Ctx): string {
  let out = v.split(ctx.home).join("<HOME>");
  for (const l of LABELS) out = out.split(ctx.lockName(l)).join(`lock:${l}.json`);
  return out.replaceAll("\\", "/");
}

function normText(text: string, ctx: Ctx, logPrefix: string): string {
  const homes = [ctx.home, ctx.home.replaceAll("\\", "/")];
  const lines: string[] = [];
  for (const line of text.replace(/\r\n/g, "\n").split("\n")) {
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
  const home = realpathSync.native(mkdtempSync(join(tmpdir(), "pb-contract-")));
  const ctx = makeCtx(home);
  try {
    mkdirSync(join(home, "ws", "rel"), { recursive: true });
    c.setup?.(ctx);
    const steps: StepResult[] = [];
    c.steps.forEach((step, i) => {
      const run = alt && i % 2 === 1 ? alt : impl;
      const [cmd, ...pre] = run.argv;
      const r = spawnSync(cmd!, [...pre, ...step.args(ctx)], {
        cwd: step.cwd ? join(home, step.cwd) : home,
        env: childEnv(ctx, run, step),
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        timeout: 120_000,
        windowsHide: true,
      });
      if (r.error) throw r.error;
      steps.push({
        exit: r.status,
        stdout: normText(r.stdout, ctx, suite.logPrefix),
        stderr: normText(r.stderr, ctx, suite.logPrefix),
      });
    });
    return {
      steps,
      files: {
        workspaces: snapshot(ctx.lockDir, ctx, LABELS),
        turns: snapshot(ctx.turnDir, ctx, LABELS),
      },
    };
  } finally {
    try {
      chmodSync(ctx.lockDir, 0o755);
    } catch {}
    rmSync(home, { recursive: true, force: true });
  }
}

/** Cases that cannot run here (a read-only directory means nothing to root or Windows). */
export function skipped(c: Case): boolean {
  if (!c.posixOnly) return false;
  return process.platform === "win32" || process.getuid?.() === 0;
}

/**
 * Windows only: what each start-token source answers in the env the cases run
 * with. Both engines read the kernel (`GetProcessTimes`); the wmic and
 * PowerShell lines are what an older phantombot would see, for comparison.
 */
export function windowsProbeReport(): string | undefined {
  if (process.platform !== "win32") return undefined;
  const home = realpathSync.native(mkdtempSync(join(tmpdir(), "pb-contract-")));
  try {
    const env = childEnv(makeCtx(home), { argv: [] }, { args: () => [] });
    const cmd = `$p = Get-CimInstance Win32_Process -Filter "ProcessId=${process.pid}"; if ($p) { $p.CreationDate.ToString("o") }`;
    const parts: string[] = [];
    const real = (...keys: string[]) =>
      Object.fromEntries(keys.flatMap((k) => (process.env[k] === undefined ? [] : [[k, process.env[k] as string]])));
    // Bisect: which part of the cases' env makes PowerShell slow. Each variant
    // is the cases' env with one group of variables put back to the runner's.
    const variants: [string, Record<string, string>][] = [
      ["cases env", env],
      ["+real USERPROFILE/HOME", { ...env, ...real("USERPROFILE", "HOMEDRIVE", "HOMEPATH") }],
      ["+real TEMP/TMP", { ...env, ...real("TEMP", "TMP") }],
      ["+ALLUSERSPROFILE/PUBLIC/etc", { ...env, ...real(...WINDOWS_EXTRA_ENV) }],
      ["runner env", { ...(process.env as Record<string, string>) }],
    ];
    const t0 = Date.now();
    const w = spawnSync("wmic", ["process", "where", `ProcessId=${process.pid}`, "get", "CreationDate"], {
      env, encoding: "utf8", windowsHide: true, timeout: 20_000,
    });
    parts.push(`wmic: ${w.error ? (w.error as NodeJS.ErrnoException).code : `exit ${w.status}`} in ${Date.now() - t0} ms`);
    for (const [label, venv] of variants) {
      const t = Date.now();
      const r = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", cmd], {
        env: venv, encoding: "utf8", windowsHide: true, timeout: 20_000,
      });
      const out = (r.stdout ?? "").trim().split(/\r?\n/).pop() ?? "";
      const err = (r.stderr ?? "").trim().split(/\r?\n/)[0] ?? "";
      parts.push(`powershell [${label}]: ${r.error ? (r.error as NodeJS.ErrnoException).code : `exit ${r.status}`} in ${Date.now() - t} ms (${out || "no output"}${err ? `; stderr: ${err}` : ""})`);
    }
    return `start-token probes: ${parts.join("; ")}; kernel (GetProcessTimes) ${nativeWindowsStartToken(process.pid)}; runner sees ${processStartToken(process.pid)}`;
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
}
