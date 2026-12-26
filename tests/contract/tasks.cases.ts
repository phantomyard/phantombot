/**
 * Contract cases for `phantombot task` (app/engine/src/tasks/). Expectations:
 * tasks.expected.json, recorded from the TypeScript engine.
 *
 * Every case starts from a memory.sqlite the TypeScript engine created and
 * stamped (`runTs` in setup, as on a real host), with task and task_run rows
 * inserted directly, the way `task add` and `tick` would have left them.
 * Times are fixed instants, so the local times `formatLocal` prints are part
 * of the recorded answer; each step names its zone in `TZ`.
 *
 * What is observable: the text, the exit code, the stderr, and what
 * memory.sqlite holds afterwards (its version stamp, journal mode and every
 * task row). A task written during a case carries the clock's times, which are
 * masked; its next run and review are kept relative to its creation.
 *
 * Not recorded here, as Rust differs from TypeScript on purpose (add_tests.rs):
 * a single-value flag or `--count` given twice is refused by name, and
 * `--no-command` and `--no-group` read as not given.
 *
 * Cases that print a local time are `unixOnly`: Bun on Windows does not take
 * its zone from `TZ`. On macOS Bun joins date and time with " at " (Apple's
 * ICU), which normText folds back to the recorded ", ".
 */

import { Database } from "bun:sqlite";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { join } from "node:path";

import { nsecEncode } from "../../src/lib/nostrIdentity.ts";
import { openVaultWithSecret } from "../../src/lib/vault.ts";
import { type Ctx, runTs, type Suite } from "./runner.ts";

const dataDir = (c: Ctx) => join(c.home, "data", "phantombot");
const memoryDb = (c: Ctx) => join(dataDir(c), "memory.sqlite");

/** 2026-12-20T16:05:00.000Z and friends: fixed, so local times are stable. */
const T = (iso: string) => iso;

interface Row {
  persona?: string;
  description: string;
  schedule?: string;
  prompt?: string;
  created_at?: string;
  last_run_at?: string | null;
  next_run_at: string;
  run_count?: number;
  next_review_at?: string;
  review_count?: number;
  active?: number;
  one_off?: number;
  expires_at?: string | null;
  max_runs?: number | null;
  created_by?: string;
  command?: string | null;
  command_secrets?: string;
  claim?: string | null;
  trusted?: number;
}

/** A pid that is certainly not running: a child that has already exited. */
function deadPid(): number {
  const r = spawnSync(process.execPath, ["-e", ""], { stdio: "ignore" });
  if (!r.pid) throw new Error("could not spawn a short-lived child");
  return r.pid;
}

const CLAIMED_AT = Date.parse("2026-12-20T15:59:30.000Z");
const claimOf = (host: string, pid: number) => JSON.stringify({ claimed_at: CLAIMED_AT, host, pid });

// db.query(), never db.prepare(): a prepare()d statement keeps the file open
// after close() in Bun, and Windows then cannot delete the case's home.
function insert(c: Ctx, rows: Row[]): number[] {
  const db = new Database(memoryDb(c));
  const ids: number[] = [];
  try {
    const q = db.query(
      `INSERT INTO tasks (persona, description, schedule, prompt, created_at, last_run_at, next_run_at, run_count,
         next_review_at, review_count, active, one_off, expires_at, max_runs, silent, created_by, command, command_secrets, claim, trusted)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?) RETURNING id`,
    );
    for (const r of rows) {
      const got = q.get(
        r.persona ?? "phantom",
        r.description,
        r.schedule ?? "",
        r.prompt ?? `prompt for ${r.description}`,
        r.created_at ?? T("2026-12-01T09:00:00.000Z"),
        r.last_run_at ?? null,
        r.next_run_at,
        r.run_count ?? 0,
        r.next_review_at ?? T("2026-12-08T09:00:00.000Z"),
        r.review_count ?? 0,
        r.active ?? 1,
        r.one_off ?? 0,
        r.expires_at ?? null,
        r.max_runs ?? null,
        r.created_by ?? "cli",
        r.command ?? null,
        r.command_secrets ?? "[]",
        r.claim ?? null,
        r.trusted ?? 0,
      ) as { id: number };
      ids.push(got.id);
    }
  } finally {
    db.close();
  }
  return ids;
}

function insertRuns(c: Ctx, taskId: number, runs: Array<[string, string, number, string, number]>): void {
  const db = new Database(memoryDb(c));
  try {
    const q = db.query(
      "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered) VALUES (?, ?, ?, ?, ?, ?)",
    );
    for (const [fired, status, exit, excerpt, delivered] of runs) q.run(taskId, fired, status, exit, excerpt, delivered);
  } finally {
    db.close();
  }
}

/** The database TypeScript would create and stamp on a real host's first task command. */
function prime(c: Ctx): void {
  runTs(c, ["task", "list"]);
}

const LONG = "line one of the output " + "z".repeat(96) + "😀 and the rest past the 120-unit cut";

/** A persona's queue as a real host has it: every shape of row. */
function seedQueue(c: Ctx): void {
  prime(c);
  const [, recur] = insert(c, [
    { description: "one-off reminder", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 },
    {
      description: "hourly mail check",
      schedule: "0 * * * *",
      next_run_at: T("2026-12-20T17:00:00.000Z"),
      last_run_at: T("2026-12-20T16:00:00.000Z"),
      run_count: 41,
      review_count: 2,
      next_review_at: T("2027-01-03T09:00:00.000Z"),
    },
    {
      description: "jira poller",
      schedule: "*/15 * * * *",
      next_run_at: T("2026-12-21T07:30:00.000Z"),
      command: "/usr/local/bin/jira-poll --quiet",
      command_secrets: JSON.stringify(["JIRA_API_KEY", 7, "JIRA_USER"]),
      expires_at: T("2027-02-01T00:00:00.000Z"),
      max_runs: 500,
      run_count: 12,
    },
    { description: "cancelled task", schedule: "0 9 * * 1", next_run_at: T("2026-12-14T08:00:00.000Z"), active: 0 },
    { description: "summer one-off", next_run_at: T("2027-07-01T00:05:00.000Z"), one_off: 1 },
    { description: "empty command is a prompt task", next_run_at: T("2026-12-22T12:00:00.000Z"), command: "", command_secrets: '["X"]' },
    { description: "kai's task", persona: "kai", next_run_at: T("2026-12-23T10:00:00.000Z"), one_off: 1 },
    { description: "corrupt claim reads as none", next_run_at: T("2026-12-24T10:00:00.000Z"), one_off: 1, claim: '{"claimed_at":"x"}' },
    { description: "secrets not an array", next_run_at: T("2026-12-25T10:00:00.000Z"), command: "true", command_secrets: '{"A":1}' },
    { description: "owner-trusted overnight job", next_run_at: T("2026-12-26T10:00:00.000Z"), one_off: 1, trusted: 1 },
  ]);
  insertRuns(c, recur!, [
    [T("2026-12-20T16:00:00.412Z"), "ok", 0, "checked 3 mailboxes", 0],
    [T("2026-12-20T15:00:00.100Z"), "error", 1, LONG, 0],
    [T("2026-12-20T14:00:00.000Z"), "held", 0, "held by the judge", 0],
    [T("2026-12-20T13:00:00.000Z"), "ok", 0, "old delivered row", 1],
  ]);
}

/** A persona dir the bootstrap leaves alone: identity plus an empty vault. */
function seedPersonaDir(c: Ctx, persona: string): void {
  const dir = join(dataDir(c), "personas", persona);
  mkdirSync(dir, { recursive: true });
  const key = new Uint8Array(createHash("sha256").update(`contract-tasks:${persona}`).digest());
  writeFileSync(join(dir, "identity.json"), JSON.stringify({ nsec: nsecEncode(key) }, null, 2) + "\n", {
    mode: 0o600,
  });
  openVaultWithSecret(dir, key).close();
}

/** A queue whose default persona has a dir, so `add` reaches its refusal gates. */
function seedAddable(c: Ctx): void {
  seedQueue(c);
  seedPersonaDir(c, "phantom");
}

/** No tasks yet, and a default persona `add` and `selftest` can file against. */
function seedEmpty(c: Ctx): void {
  prime(c);
  seedPersonaDir(c, "phantom");
}

/** A row written during the case: its times are the clock's, not a seed's. */
function maskNewTimes(r: Record<string, unknown>): Record<string, unknown> {
  if (Math.abs(Date.now() - Date.parse(String(r.created_at))) > 3600_000) return r;
  const created = Date.parse(String(r.created_at));
  // Kept as the distance from `created_at`, to the minute; an hourly task runs
  // on the hour, so there it is whether that is the NEXT whole hour.
  const after = (v: unknown) => `<CREATED + ${Math.round((Date.parse(String(v)) - created) / 60_000)}m>`;
  const nextHour = (Math.floor(created / 3600_000) + 1) * 3600_000;
  const next = r.schedule && Date.parse(String(r.next_run_at)) === nextHour ? "<NEXT WHOLE HOUR>" : after(r.next_run_at);
  return { ...r, created_at: "<TIME>", next_run_at: next, next_review_at: after(r.next_review_at) };
}

/** Claims: one live on this host, one whose runner died, one from another host. */
function seedClaims(c: Ctx): void {
  prime(c);
  insert(c, [
    { description: "running now", next_run_at: T("2026-12-20T16:00:00.000Z"), one_off: 1, claim: claimOf(hostname(), process.pid) },
    { description: "runner died", next_run_at: T("2026-12-20T16:01:00.000Z"), one_off: 1, claim: claimOf(hostname(), deadPid()) },
    { description: "other host", next_run_at: T("2026-12-20T16:02:00.000Z"), one_off: 1, claim: claimOf("some-other-host", deadPid()) },
  ]);
}

function dbSnapshot(c: Ctx): string[] {
  let db: Database;
  try {
    db = new Database(memoryDb(c), { readwrite: true, create: false });
  } catch {
    return ["(no memory.sqlite)"];
  }
  try {
    const v = (db.query("PRAGMA user_version").get() as { user_version: number }).user_version;
    const mode = (db.query("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode;
    const out = [`user_version=${v} journal_mode=${mode}`];
    for (const row of db.query("SELECT * FROM tasks ORDER BY id").all() as Array<Record<string, unknown>>) {
      const r = maskNewTimes(row);
      out.push(JSON.stringify({ ...r, claim: r.claim ? String(r.claim).replace(/"pid":\d+/, '"pid":"<PID>"').replace(`"host":${JSON.stringify(hostname())}`, '"host":"<HOST>"') : r.claim }));
    }
    const runs = (db.query("SELECT count(*) AS n FROM task_runs").get() as { n: number }).n;
    out.push(`task_runs: ${runs}`);
    return out;
  } finally {
    db.close();
  }
}

const AMS = { TZ: "Europe/Amsterdam" };
/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { ...AMS, NO_COLOR: "1" };
// Local times are the engine's everywhere now (app/engine/src/localtime.rs
// reads the bundled zone database, so no platform hands over for zones).
const step = (args: string[], env: Record<string, string> = AMS, color?: boolean) => ({
  args: () => ["task", ...args],
  env,
  ...(color === undefined ? {} : { color }),
});

export const tasksSuite: Suite = {
  area: "tasks",
  logPrefix: "task",
  files: (c) => ({ memory: dbSnapshot(c) }),
  // The recording machine's hostname must not leak into the expected file:
  // CI runners have other names. "some-other-host" stays literal on purpose.
  normText: (t) => t.replace(/pid \d+\)/g, "pid <PID>)").replace(/\bGMT\+0\b/g, "GMT").replace(/(\d{4}) at (\d{1,2}:\d{2})/g, "$1, $2").replace(/(fires at: +)\S.* \(<TIME>\)/g, "$1<LOCAL> (<TIME>)").split(`(host ${hostname()},`).join("(host <HOST>,"),
  cases: [
    {
      name: "an empty queue, and ids that are not there",
      setup: prime,
      steps: [step(["list"], {}), step(["list", "--all"], {}), step(["show", "99"], {}), step(["log", "7"], {}), step(["show", "007"], {})],
    },
    {
      name: "list: active tasks by next run, then --all with the inactive ones",
      unixOnly: true,
      setup: seedQueue,
      steps: [step(["list"]), step(["list", "--all"]), step(["list"], { TZ: "UTC" }), step(["list"], { TZ: "Asia/Kolkata" })],
    },
    {
      name: "show: every field, local times in three zones",
      unixOnly: true,
      setup: seedQueue,
      steps: [
        step(["show", "1"]),
        step(["show", "2"]),
        step(["show", "3"]),
        step(["show", "3"], { TZ: "Etc/UTC" }),
        step(["show", "4"], { TZ: "Australia/Lord_Howe" }),
        step(["show", "5"]),
        step(["show", "6"]),
        step(["show", "8"]),
        step(["show", "9"]),
        step(["show", "0002"]),
      ],
    },
    {
      name: "log: runs newest first, flags, and the 120-unit excerpt cut",
      unixOnly: true,
      setup: seedQueue,
      steps: [step(["log", "2"]), step(["log", "1"]), step(["log", "2"], { TZ: "Asia/Kolkata" })],
    },
    {
      name: "--persona and PHANTOMBOT_PERSONA pick the queue",
      unixOnly: true,
      setup: (c) => {
        seedQueue(c);
        // Launched as kai once, so its dir, identity and vault exist as on a real host.
        mkdirSync(join(dataDir(c), "personas", "kai"), { recursive: true });
        runTs(c, ["task", "list"], { PHANTOMBOT_PERSONA: "kai" });
      },
      steps: [
        step(["list", "--persona", "kai"]),
        { ...step(["list"]), env: { ...AMS, PHANTOMBOT_PERSONA: "kai" } },
        step(["list", "--persona=kai", "--all"]),
      ],
    },
    {
      name: "claims: running here, a dead runner, another host's",
      unixOnly: true,
      setup: seedClaims,
      steps: [step(["list"]), step(["show", "1"]), step(["show", "2"]), step(["show", "3"])],
    },
    // ---- cancel (R2 writes) ---------------------------------------------
    {
      name: "cancel: an existing id goes inactive; an unknown id exits 1",
      setup: seedQueue,
      steps: [
        step(["cancel", "2"], {}),
        step(["cancel", "2"], {}),
        step(["cancel", "99"], {}),
        step(["cancel", "0004"], {}),
        step(["cancel", "7"], {}),
      ],
    },
    // ---- unusual rows, databases and personas ----------------------------
    {
      // Bun 1.4 prints London in winter `GMT`, Bun 1.5 `GMT+0` (normText folds both).
      name: "a zone at a zero offset (London in winter)",
      unixOnly: true,
      setup: seedQueue,
      steps: [step(["list"], { TZ: "Europe/London" }), step(["log", "2"], { TZ: "Europe/Lisbon" })],
    },
    {
      name: "a zone with an abbreviated name (CST)",
      unixOnly: true,
      setup: seedQueue,
      steps: [step(["list"], { TZ: "America/Tegucigalpa" }), step(["show", "2"], { TZ: "America/New_York" })],
    },
    {
      name: "a time not in the engine's ISO form",
      unixOnly: true,
      setup: (c) => {
        prime(c);
        insert(c, [{ description: "short iso", next_run_at: "2026-12-20T16:05:00Z", one_off: 1 }]);
      },
      steps: [step(["list"]), step(["show", "1"])],
    },
    {
      name: "two tasks due at the same instant",
      unixOnly: true,
      setup: (c) => {
        prime(c);
        insert(c, [
          { description: "first", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 },
          { description: "second", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 },
        ]);
      },
      steps: [step(["list"])],
    },
    {
      name: "a secrets cell that is not JSON, a fractional claim time",
      unixOnly: true,
      setup: (c) => {
        prime(c);
        insert(c, [
          { description: "bad secrets", next_run_at: T("2026-12-20T16:05:00.000Z"), command: "true", command_secrets: "[oops" },
          { description: "odd claim", next_run_at: T("2026-12-20T16:06:00.000Z"), claim: '{"claimed_at":1797782370000.5,"host":"x","pid":1}' },
        ]);
      },
      steps: [step(["show", "1"]), step(["show", "2"])],
    },
    {
      name: "an unstamped database is stamped by TypeScript; no database is created",
      setup: (c) => {
        prime(c);
        const db = new Database(memoryDb(c));
        db.exec("PRAGMA user_version = 0");
        db.close();
      },
      steps: [step(["list"], {}), step(["list"], {})],
    },
    {
      name: "no memory.sqlite yet",
      setup: (c) => {
        prime(c);
        for (const s of ["", "-wal", "-shm"]) rmSync(memoryDb(c) + s, { force: true });
        mkdirSync(dataDir(c), { recursive: true });
      },
      steps: [step(["show", "1"], {})],
    },
    {
      name: "a persona that does not exist",
      setup: prime,
      steps: [step(["list", "--persona", "ghost"], {})],
    },
    {
      name: "cancel on a database TypeScript would stamp",
      setup: (c) => {
        prime(c);
        insert(c, [{ description: "later", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 }]);
        const db = new Database(memoryDb(c));
        db.exec("PRAGMA user_version = 2");
        db.close();
      },
      steps: [step(["cancel", "1"], {})],
    },
    {
      name: "cancel on a database not in WAL mode",
      setup: (c) => {
        prime(c);
        insert(c, [{ description: "later", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 }]);
        const db = new Database(memoryDb(c));
        db.exec("PRAGMA journal_mode = DELETE");
        db.close();
      },
      steps: [step(["cancel", "1"], {})],
    },
    {
      name: "cancel with no database yet",
      setup: (c) => {
        prime(c);
        for (const s of ["", "-wal", "-shm"]) rmSync(memoryDb(c) + s, { force: true });
        mkdirSync(dataDir(c), { recursive: true });
      },
      steps: [step(["cancel", "1"], {})],
    },
    {
      name: "cancel with an id TypeScript has to coerce",
      setup: (c) => {
        prime(c);
        insert(c, [{ description: "later", next_run_at: T("2026-12-20T16:05:00.000Z"), one_off: 1 }]);
      },
      steps: [step(["cancel", "abc"], {}), step(["cancel", "1.0"], {}), step(["cancel", "1", "2"], {}), step(["cancel", "--help"], {})],
    },
    // ---- add: the --trusted and --group refusal gates (R2) ---------------
    {
      name: "add: --trusted refused from an untrusted turn, a sandbox and a command task",
      setup: seedAddable,
      steps: [
        step(["add", "p", "d", "--in", "10m", "--trusted"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1" }),
        step(["add", "p", "d", "--in", "10m", "--trusted"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1", PHANTOMBOT_SECURITY_SESSION: "sess-1" }),
        step(["add", "p", "d", "--in", "10m", "--trusted"], { TZ: "Europe/Amsterdam", PHANTOMBOT_COMMAND_TASK: "1", PHANTOMBOT_TURN_ID: "turn-1" }),
        step(["add", "p", "d", "--in", "10m", "--trusted", "--command", "/bin/true"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TRUSTED: "1" }),
      ],
    },
    {
      name: "add: --group refused from the same callers",
      setup: seedAddable,
      steps: [
        step(["add", "p", "d", "--in", "10m", "--group", "g-1"], { TZ: "Europe/Amsterdam", PHANTOMBOT_CONVERSATION: "conv-1" }),
        step(["add", "p", "d", "--in", "10m", "--group", "g-1"], { TZ: "Europe/Amsterdam", PHANTOMBOT_SECURITY_SESSION: "sess-1" }),
        step(["add", "p", "d", "--in", "10m", "--group", "g-1"], { TZ: "Europe/Amsterdam", PHANTOMBOT_COMMAND_TASK: "1", PHANTOMBOT_TURN_ID: "turn-1" }),
        step(["add", "p", "d", "--in", "10m", "--command", "/bin/true", "--group", "g-1"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TRUSTED: "1" }),
      ],
    },
    {
      name: "add: --silent warns before a refusal; a blank --command is refused",
      setup: seedAddable,
      steps: [
        step(["add", "p", "d", "--in", "10m", "--silent", "--trusted"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1" }),
        step(["add", "p", "d", "--in", "10m", "--command", "   "], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1" }),
      ],
    },
    {
      name: "add: a persona with no dir is refused before the store is touched",
      setup: seedQueue,
      steps: [
        step(["add", "p", "d", "--in", "10m", "--trusted", "--persona", "nobody"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1" }),
      ],
    },
    {
      name: "add: a refusal on a database Rust will not open still refuses (and creates it)",
      setup: (c) => seedPersonaDir(c, "phantom"),
      steps: [
        step(["add", "p", "d", "--in", "10m", "--trusted"], { TZ: "Europe/Amsterdam", PHANTOMBOT_TURN_ID: "turn-1" }),
      ],
    },
    // ---- add and selftest: what a successful one prints and stores --------
    {
      name: "add: a one-off, a recurring and a command task",
      setup: seedEmpty,
      steps: [
        step(["add", "p", "d", "--in", "10m"]),
        step(["add", "p", "d", "--every", "1h", "--count", "3"]),
        step(["add", "p", "d", "--every", "1h", "--command", "true", "--secret", "A", "--secret=B"]),
      ],
    },
    {
      name: "add: extra and numeric positionals, unknown, empty, negated and repeated flags",
      setup: seedEmpty,
      steps: [
        step(["add", "p", "d", "extra", "--in", "10m"]),
        step(["add", "123", "007", "--in", "10m", "--bogus"]),
        step(["add", "p", "d", "--in", "10m", "--persona", ""]),
        step(["add", "p", "d", "--in", "10m", "--no-persona", "--no-trusted", "--no-secret"]),
        step(["add", "p", "d", "--in", "10m", "--silent", "--silent"]),
        step(["add", "p", "d", "--every", "1h", "--count", "0"]),
        step(["add", "p", "d", "--in", "10m", "--command", ""]),
        step(["add", "p", "d", "--in", "10m", "--group", ""]),
        step(["add", "p", "d", "--in"]),
      ],
    },
    {
      name: "selftest: plain, with an extra positional and with an empty --persona",
      setup: seedEmpty,
      steps: [step(["selftest"]), step(["selftest", "x", "--bogus"]), step(["selftest", "--persona", ""])],
    },
    {
      name: "help and subcommand help",
      steps: [
        step(["--help"], PLAIN),
        step(["-h"], PLAIN),
        step(["add", "--help"], PLAIN),
        step(["list", "-h"], PLAIN),
        step(["show", "--help"], PLAIN),
        step(["cancel", "--help"], PLAIN),
        step(["log", "--help"], PLAIN),
        step(["selftest", "--help"], PLAIN),
        step(["add", "--help"], { FORCE_COLOR: "1" }, true),
      ],
    },
    {
      name: "usage errors",
      setup: prime,
      steps: [
        step(["show"], PLAIN),
        step(["add"], PLAIN),
        step(["add", "only a prompt"], PLAIN),
        step(["bogus"], PLAIN),
        step(["show", "-1"], PLAIN),
        step(["show"], { FORCE_COLOR: "1" }, true),
      ],
    },
    {
      name: "parser corner cases: extra positionals, --all=, repeated and unknown flags",
      setup: prime,
      steps: [
        step(["list", "x"]),
        step(["list", "--all=true"]),
        step(["list", "--no-all"]),
        step(["log", "1", "--all"]),
        step(["show", "1", "2"]),
      ],
    },
    {
      name: "ids read as JavaScript reads a number",
      setup: prime,
      steps: [step(["show", "0x10"]), step(["show", "1.5"]), step(["show", "1e3"])],
    },
  ],
};
