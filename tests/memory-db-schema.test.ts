/**
 * memory.sqlite carries ONE schema version (#852 S3 memory, D0; invariant 102).
 *
 * The pinned shape below is the anti-drift gate between the TypeScript and
 * Rust engines: change any table or index and the hash stops matching until
 * MEMORY_DB_SCHEMA_VERSION is bumped and the new hash is ADDED (old entries
 * never change), and the Rust engine's copy of the number (memdb.rs) has to
 * move with it.
 */
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openTaskStore } from "../src/lib/tasks.ts";
import {
  ensureMemoryDbSchema,
  MEMORY_DB_SCHEMA_VERSION,
  memoryDbSchemaVersion,
} from "../src/memory/dbSchema.ts";
import { openDrawerStore } from "../src/memory/drawerSync.ts";
import { openJournalStore } from "../src/memory/journalIngest.ts";
import { openMemoryStore } from "../src/memory/store.ts";
import { shape } from "./helpers/sqliteShape.ts";

/** sha256 of {@link shape} per released version. Append; never edit. */
const SHAPES: Record<number, string> = {
  1: "cc98a69aea2170535717d40ff2f305605f17be881f72905c2ddeaab6bcb746c4",
  2: "05497cfadef2d6f6d4f363d5b3f52ec8a28695084b9fb73eba55978f2b0b62b7",
  3: "565f3ebd4f0d41660425a3c7e57f00c114c110531784fa123ceaf1cca003f5d1",
};

/**
 * Differences a migrated file keeps from a fresh one, on purpose. Each is a
 * column DEFAULT no writer relies on: every INSERT names the column. A Rust
 * writer must do the same.
 *
 * - durable_fact_extract_requests.generation: fresh DEFAULT 0, migrated
 *   DEFAULT 1 (legacy rows start at 1; the upsert always writes it).
 */
const LEGACY_DEFAULTS: Record<string, string> = {
  "durable_fact_extract_requests.generation": "1",
};

type Shape = Array<{
  name: string;
  cols: Array<Array<string | number | null>>;
  defs: string[];
}>;

/**
 * Mask the allowed LEGACY_DEFAULTS in a shape. `legacy` true masks only the
 * exact legacy value (a migrated file); false masks whatever the fresh
 * default is. Any other difference still shows.
 */
function maskDefaults(raw: string, legacy: boolean): string {
  const parsed = JSON.parse(raw) as Shape;
  for (const t of parsed) {
    for (const c of t.cols) {
      const want = LEGACY_DEFAULTS[`${t.name}.${c[0]}`];
      if (want === undefined) continue;
      if (!legacy || c[3] === want) c[3] = "*";
      t.defs = t.defs
        .map((d) =>
          d.startsWith(`${c[0]} `) || d.startsWith(`"${c[0]}" `)
            ? d.replace(
                legacy ? new RegExp(`\\bdefault ${want}\\b`) : /\bdefault \S+/,
                "default *",
              )
            : d,
        )
        .sort();
    }
  }
  return JSON.stringify(parsed);
}

const hash = (s: string) => createHash("sha256").update(s).digest("hex");

function fresh(): Database {
  const db = new Database(":memory:");
  ensureMemoryDbSchema(db);
  return db;
}

describe("memory.sqlite schema version", () => {
  test("a fresh file is stamped with the current version", () => {
    const db = fresh();
    expect(memoryDbSchemaVersion(db)).toBe(MEMORY_DB_SCHEMA_VERSION);
    db.close();
  });

  test("the schema matches the shape pinned for this version", () => {
    const db = fresh();
    const got = hash(shape(db));
    db.close();
    // Failing here means the memory.sqlite schema changed. Bump
    // MEMORY_DB_SCHEMA_VERSION (and memdb.rs), then ADD the printed hash
    // under the new number. Do not edit an existing entry.
    expect({ version: MEMORY_DB_SCHEMA_VERSION, hash: got }).toEqual({
      version: MEMORY_DB_SCHEMA_VERSION,
      hash: SHAPES[MEMORY_DB_SCHEMA_VERSION] ?? "(none pinned)",
    });
  });

  test("the Rust engine expects the same version", () => {
    const rs = readFileSync(
      join(import.meta.dir, "..", "app", "engine", "src", "memdb.rs"),
      "utf8",
    );
    const m = rs.match(/pub const MEMORY_DB_SCHEMA_VERSION: i64 = (\d+);/);
    expect(m).not.toBeNull();
    expect(Number(m?.[1])).toBe(MEMORY_DB_SCHEMA_VERSION);
  });

  test("a legacy unstamped file migrates to exactly the fresh shape", () => {
    // The oldest shapes the migrations still handle: turns before
    // embeddable/source/origin, durable_facts scoped per conversation, the
    // first #626 queue, tasks before one-off/command/claim.
    const db = new Database(":memory:");
    db.exec(`
      CREATE TABLE turns (
        id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL,
        conversation TEXT NOT NULL,
        role TEXT NOT NULL CHECK (role IN ('user','assistant')),
        text TEXT NOT NULL, created_at TEXT NOT NULL);
      INSERT INTO turns (persona, conversation, role, text, created_at)
        VALUES ('p', 'tick:1', 'assistant', '[notification] hi', 't');
      CREATE TABLE durable_facts (
        id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL,
        conversation TEXT NOT NULL, fact TEXT NOT NULL,
        fact_norm TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 0.5,
        source_turn_id INTEGER, created_at TEXT NOT NULL,
        last_seen_at TEXT NOT NULL,
        UNIQUE (persona, conversation, fact_norm));
      CREATE TABLE durable_fact_extract_requests (
        persona TEXT NOT NULL, conversation TEXT NOT NULL,
        requested_at TEXT NOT NULL, PRIMARY KEY (persona, conversation));
      CREATE TABLE tasks (
        id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL,
        description TEXT NOT NULL, schedule TEXT NOT NULL,
        prompt TEXT NOT NULL, created_at TEXT NOT NULL, last_run_at TEXT,
        next_run_at TEXT NOT NULL, run_count INTEGER NOT NULL DEFAULT 0,
        next_review_at TEXT NOT NULL,
        review_count INTEGER NOT NULL DEFAULT 0,
        active INTEGER NOT NULL DEFAULT 1);
    `);
    expect(memoryDbSchemaVersion(db)).toBe(0);
    ensureMemoryDbSchema(db);
    expect(memoryDbSchemaVersion(db)).toBe(MEMORY_DB_SCHEMA_VERSION);
    const ref = fresh();
    expect(maskDefaults(shape(db), true)).toBe(maskDefaults(shape(ref), false));
    // The rows a writer depends on came through the migrations.
    expect(
      db.query("SELECT origin, source, embeddable FROM turns").get(),
    ).toEqual({ origin: "notification", source: "self", embeddable: 1 });
    ref.close();
    db.close();
  });

  describe("the fingerprint sees every constraint change (mutations)", () => {
    // Rebuild the CURRENT schema from its own DDL with one edit applied, and
    // prove the shape moves. A mutation the shape cannot see is a schema
    // change that could ship under the same version number.
    const ddl = (): Array<{ type: string; sql: string }> => {
      const db = fresh();
      const rows = db
        .query(
          "SELECT type, sql FROM sqlite_master WHERE sql IS NOT NULL " +
            "AND name NOT LIKE 'sqlite_%' ORDER BY type = 'table' DESC, name",
        )
        .all() as Array<{ type: string; sql: string }>;
      db.close();
      return rows;
    };
    const rebuild = (edit: (sql: string) => string): string => {
      const db = new Database(":memory:");
      for (const r of ddl()) db.exec(edit(r.sql));
      const got = shape(db);
      db.close();
      return got;
    };
    const base = (() => {
      const db = fresh();
      const s = shape(db);
      db.close();
      return s;
    })();

    test("an unedited rebuild has the same shape (control)", () => {
      expect(rebuild((s) => s)).toBe(base);
    });

    const mutations: Array<[string, string | RegExp, string]> = [
      ["widen turns.role CHECK", "('user','assistant')", "('user','assistant','system')"],
      ["drop task_runs foreign key", "REFERENCES tasks(id)", ""],
      ["add an ON DELETE action", "REFERENCES tasks(id)", "REFERENCES tasks(id) ON DELETE CASCADE"],
      ["add a table CHECK", /\)\s*$/, ", CHECK (1 = 1))"],
      ["add a column collation", /conversation TEXT NOT NULL/, "conversation TEXT NOT NULL COLLATE NOCASE"],
      ["make an index partial", /(CREATE INDEX idx_tasks_active_next[^;]*)$/, "$1 WHERE active = 1"],
      ["change an index collation", /(CREATE INDEX idx_turns_persona_time\s+ON turns\s*\(\s*persona)/, "$1 COLLATE NOCASE"],
      ["drop turns.id AUTOINCREMENT", /(CREATE TABLE turns[\s\S]*?INTEGER PRIMARY KEY) AUTOINCREMENT/, "$1"],
      ["make the task_runs foreign key DEFERRABLE", "REFERENCES tasks(id)", "REFERENCES tasks(id) DEFERRABLE INITIALLY DEFERRED"],
      ["add an ON CONFLICT clause", /(CREATE TABLE capture_log[\s\S]*?NOT NULL)/, "$1 ON CONFLICT IGNORE"],
      ["add a generated column", /(CREATE TABLE capture_log[\s\S]*)\)\s*$/, "$1, gen_probe INTEGER GENERATED ALWAYS AS (1) VIRTUAL)"],
      ["make a table STRICT", /(CREATE TABLE capture_log[\s\S]*\))\s*$/, "$1 STRICT"],
    ];
    for (const [label, from, to] of mutations) {
      test(label, () => {
        let hit = false;
        const got = rebuild((sql) => {
          if (hit) return sql;
          const next = typeof from === "string" ? sql.replace(from, to) : sql.replace(from, to);
          if (next !== sql) hit = true;
          return next;
        });
        expect(hit).toBe(true); // the mutation found its target
        expect(got).not.toBe(base);
      });
    }
  });

  test("the stamp never goes down (a rollback keeps a newer file trusted)", () => {
    const db = new Database(":memory:");
    db.exec(`PRAGMA user_version = ${MEMORY_DB_SCHEMA_VERSION + 5}`);
    ensureMemoryDbSchema(db);
    expect(memoryDbSchemaVersion(db)).toBe(MEMORY_DB_SCHEMA_VERSION + 5);
    db.close();
  });

  describe("every opener leaves the whole file current and stamped", () => {
    let dir: string;
    beforeEach(async () => {
      dir = await mkdtemp(join(tmpdir(), "phantombot-memdb-"));
    });
    afterEach(async () => {
      await rm(dir, { recursive: true, force: true });
    });

    const check = (path: string) => {
      const db = new Database(path, { readonly: true });
      const ref = fresh();
      expect(memoryDbSchemaVersion(db)).toBe(MEMORY_DB_SCHEMA_VERSION);
      expect(shape(db)).toBe(shape(ref));
      ref.close();
      db.close();
    };

    test("openMemoryStore", async () => {
      const p = join(dir, "memory.sqlite");
      await (await openMemoryStore(p)).close();
      check(p);
    });
    test("openJournalStore", async () => {
      const p = join(dir, "memory.sqlite");
      (await openJournalStore(p)).close();
      check(p);
    });
    test("openDrawerStore", async () => {
      const p = join(dir, "memory.sqlite");
      (await openDrawerStore(p)).close();
      check(p);
    });
    test("openTaskStore", async () => {
      const p = join(dir, "memory.sqlite");
      (await openTaskStore(p)).close();
      check(p);
    });
  });
});
