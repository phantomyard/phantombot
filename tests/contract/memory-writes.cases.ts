/**
 * Contract cases for `phantombot memory capture` — R1 memory writes, ported to
 * Rust behind `PHANTOMYARD_CONTRACT_ROUTE=memory` (app/engine/src/memory/
 * capture.rs; app/PLAN.md R1). Expectations: memory-writes.expected.json,
 * recorded from the TypeScript engine.
 *
 * Every case starts from a persona a real host has: its directory, identity,
 * vault, memory.sqlite and a search index the TypeScript engine has written
 * (`runTs` in setup). A capture's date is the day the case runs, so the
 * snapshot normalises dates and ISO timestamps: what is under test is that one
 * tagged journal row per capture, its `capture_log` entry, the persona it
 * belongs to, the conversation key, and the open-day index publish.
 *
 * `fallback` cases are the forms Rust hands to TypeScript on purpose: `--help`,
 * a missing `--tag`, an extra or numeric-looking positional.
 */

import { Database } from "bun:sqlite";
import { mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";

import { type Ctx, runTs, type Suite } from "./runner.ts";

const dataDir = (c: Ctx) => join(c.home, "data", "phantombot");
const pdir = (c: Ctx, persona: string) => join(dataDir(c), "personas", persona);
const memoryDb = (c: Ctx) => join(dataDir(c), "memory.sqlite");

/** Dates and ISO timestamps vary with the day the case runs: fold them out. */
function norm(v: unknown): string {
  return String(v)
    .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z/g, "<TIME>")
    .replace(/\d{4}-\d{2}-\d{2}/g, "<DATE>")
    .replace(/\d{8}T\d{6}Z/g, "<STAMP>");
}

/** A persona as a real host has it: dir, identity, vault, memory.sqlite, index. */
function prime(c: Ctx, persona = "phantom"): void {
  mkdirSync(pdir(c, persona), { recursive: true });
  const env: Record<string, string> =
    persona === "phantom" ? {} : { PHANTOMBOT_PERSONA: persona };
  runTs(c, ["memory", "capture", "bootstrap seed row", "--tag", "decision"], env);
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
    const out = [`user_version=${v}`];
    const rows = db
      .query(
        "SELECT persona, date, content, content_norm, tags, source, conversation, created_at FROM journal_entries ORDER BY persona, date, created_at, id",
      )
      .all() as Array<Record<string, unknown>>;
    for (const r of rows) {
      out.push(
        `journal ${JSON.stringify({
          persona: r.persona,
          date: norm(r.date),
          content: r.content,
          content_norm: r.content_norm,
          tags: r.tags,
          source: r.source,
          conversation: r.conversation,
          created_at: norm(r.created_at),
        })}`,
      );
    }
    const logs = db
      .query("SELECT persona, conversation, tags, created_at FROM capture_log ORDER BY id")
      .all() as Array<Record<string, unknown>>;
    for (const r of logs) {
      out.push(
        `capture_log ${JSON.stringify({
          persona: r.persona,
          conversation: r.conversation,
          tags: r.tags,
          created_at: norm(r.created_at),
        })}`,
      );
    }
    return out;
  } finally {
    db.close();
  }
}

function indexSnapshot(c: Ctx): string[] {
  const dir = join(dataDir(c), "memory-index");
  let names: string[] = [];
  try {
    names = readdirSync(dir)
      .filter((n) => n.endsWith(".sqlite"))
      .sort();
  } catch {}
  const out = [`sqlite: ${names.join(", ") || "(none)"}`];
  for (const name of names) {
    const db = new Database(join(dir, name), { readwrite: true, create: false });
    try {
      const v = (db.query("PRAGMA user_version").get() as { user_version: number }).user_version;
      out.push(`${name} user_version=${v}`);
      for (const r of db.query("SELECT path, virtual FROM files ORDER BY path").all() as Array<{
        path: string;
        virtual: number;
      }>) {
        out.push(`  ${norm(r.path)}${r.virtual ? " (virtual)" : ""}`);
      }
    } finally {
      db.close();
    }
  }
  return out;
}

/** Today's daily file only appears on the fallback write path: list the dir. */
function dailySnapshot(c: Ctx): string[] {
  const out: string[] = [];
  for (const persona of ["phantom", "kai"]) {
    let names: string[] = [];
    try {
      names = readdirSync(join(pdir(c, persona), "memory")).sort();
    } catch {}
    for (const n of names) out.push(`${persona}/${norm(n)}`);
  }
  return out;
}

const BACKUP_NAME = /^memory\.[0-9]{8}T[0-9]{6}Z\.sqlite$/;

/** The restore point a case's `memory backup` took, by full path. */
function backupFile(ctx: Ctx): string {
  const dir = join(dataDir(ctx), "backups");
  const name = readdirSync(dir).find((n) => BACKUP_NAME.test(n));
  if (!name) throw new Error("no restore point in " + dir);
  return join(dir, name);
}

/** Restore points and the copy a restore moves the live database aside to. */
function backupSnapshot(c: Ctx): string[] {
  const out: string[] = [];
  let points: string[] = [];
  try {
    points = readdirSync(join(dataDir(c), "backups")).filter((n) => !n.startsWith(".")).sort();
  } catch {}
  out.push(`backups: ${points.map(norm).join(",") || "(none)"}`);
  let prev: string[] = [];
  try {
    prev = readdirSync(dataDir(c)).filter((n) => n.includes(".pre-restore-")).sort();
  } catch {}
  out.push(`pre-restore: ${prev.map(norm).join(",") || "(none)"}`);
  return out;
}

const S = (args: string[], env: Record<string, string> = {}) => ({
  args: () => ["memory", "capture", ...args],
  env,
});

export const memoryWritesSuite: Suite = {
  area: "memory-writes",
  route: "memory",
  logPrefix: "journal",
  // A restore point's name carries the second it was taken.
  normText: (t) => t.replace(/\d{8}T\d{6}Z/g, "<STAMP>"),
  files: (c) => ({
    memory: dbSnapshot(c),
    index: indexSnapshot(c),
    daily: dailySnapshot(c),
    backups: backupSnapshot(c),
  }),
  cases: [
    {
      name: "a capture files one tagged journal row, logs it, and indexes the open day",
      setup: (c) => prime(c),
      steps: [
        S(["Check the gateway after every deploy", "--tag", "lesson"]),
        S(["Drafted the rust port plan", "--tag", "decision", "--tag", "lesson"]),
        S(["  padded text  ", "--tag", "  Lesson "]),
      ],
    },
    {
      name: "conversation: --conversation, then PHANTOMBOT_CONVERSATION, then cli:default",
      setup: (c) => prime(c),
      steps: [
        S(["default conversation probe", "--tag", "norm"]),
        S(["tick conversation probe", "--tag", "norm"], { PHANTOMBOT_CONVERSATION: "tick:2538" }),
        S(["explicit conversation probe", "--tag", "norm", "--conversation", "tick:9"], {
          PHANTOMBOT_CONVERSATION: "tick:2538",
        }),
      ],
    },
    {
      name: "the same text again merges its tags into one row",
      setup: (c) => prime(c),
      steps: [S(["merge probe", "--tag", "decision"]), S(["merge probe", "--tag", "lesson"])],
    },
    {
      name: "--persona and PHANTOMBOT_PERSONA pick the persona captured into",
      setup: (c) => {
        prime(c);
        prime(c, "kai");
      },
      steps: [
        S(["kai probe via flag", "--tag", "person", "--persona", "kai"]),
        S(["kai probe via env", "--tag", "person"], { PHANTOMBOT_PERSONA: "kai" }),
      ],
    },
    {
      name: "refusals: unknown tag, empty text, empty tag, plural tag synonyms",
      setup: (c) => prime(c),
      steps: [
        S(["something", "--tag", "bogus"]),
        S(["   ", "--tag", "decision"]),
        S(["something", "--tag", ""]),
        S(["decision and norm", "--tag", "decisions", "--tag", "norms"]),
      ],
    },
    {
      name: "a persona with no dir",
      steps: [S(["ghost persona probe", "--tag", "decision"])],
    },
    {
      name: "forms Rust hands to TypeScript: help, a missing tag, extra or odd positionals",
      fallback: true,
      setup: (c) => prime(c),
      steps: [
        { args: () => ["memory", "capture", "--help"], env: {} },
        S(["missing tag probe"]),
        S(["a", "b", "--tag", "decision"]),
        S(["007", "--tag", "decision"]),
      ],
    },
    {
      name: "memory backup and restore: a snapshot, its listing, and rolling back a later capture",
      setup: (c) => prime(c),
      steps: [
        { args: () => ["memory", "backup", "--list"] },
        { args: () => ["memory", "backup"] },
        { args: () => ["memory", "backup", "--list"] },
        S(["captured after the snapshot", "--tag", "norm"]),
        { args: (ctx) => ["memory", "restore", "--from", backupFile(ctx)] },
        { args: (ctx) => ["memory", "restore", "--from", backupFile(ctx), "--yes"] },
      ],
    },
    {
      name: "memory backup: nothing to snapshot, and a missing --from",
      steps: [{ args: () => ["memory", "backup"] }, { args: () => ["memory", "restore"] }],
    },
  ],
};
