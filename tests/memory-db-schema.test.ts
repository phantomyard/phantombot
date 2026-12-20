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

/** sha256 of {@link shape} per released version. Append; never edit. */
const SHAPES: Record<number, string> = {
  1: "a07e2c6958a79902430fde73337a7b5b083849cc4efd12a2af63ddc838bb0793",
};

/**
 * The file's shape, independent of column ORDER and of DDL text: an ALTER
 * appends a column to the stored CREATE statement differently from a fresh
 * CREATE, and the two must count as the same schema.
 */
function shape(db: Database): string {
  const tables = db
    .query(
      "SELECT name FROM sqlite_master WHERE type = 'table' " +
        "AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .all() as Array<{ name: string }>;
  const out = tables.map(({ name }) => {
    const cols = (
      db.query(`PRAGMA table_info("${name}")`).all() as Array<{
        name: string;
        type: string;
        notnull: number;
        dflt_value: string | null;
        pk: number;
      }>
    )
      .map((c) => [c.name, c.type, c.notnull, c.dflt_value, c.pk])
      .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
    const indexes = (
      db.query(`PRAGMA index_list("${name}")`).all() as Array<{
        name: string;
        unique: number;
        origin: string;
      }>
    )
      .map((ix) => {
        const on = (
          db.query(`PRAGMA index_xinfo("${ix.name}")`).all() as Array<{
            name: string | null;
            desc: number;
            key: number;
          }>
        )
          .filter((c) => c.key === 1)
          .map((c) => `${c.name}${c.desc ? " DESC" : ""}`);
        // Autoindex names are positional (sqlite_autoindex_<t>_N); key them
        // by what they cover instead.
        const label = ix.origin === "c" ? ix.name : ix.origin;
        return [label, ix.unique, on.join(",")];
      })
      .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
    return { name, cols, indexes };
  });
  return JSON.stringify(out);
}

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

function freshDefaults(legacyShape: string): string {
  const parsed = JSON.parse(legacyShape) as Array<{
    name: string;
    cols: Array<[string, string, number, string | null, number]>;
  }>;
  for (const t of parsed) {
    for (const c of t.cols) {
      const key = `${t.name}.${c[0]}`;
      if (key in LEGACY_DEFAULTS && c[3] === LEGACY_DEFAULTS[key]) c[3] = "*";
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
    const legacy = freshDefaults(shape(db));
    const want = JSON.parse(shape(ref)) as Array<{
      name: string;
      cols: Array<[string, string, number, string | null, number]>;
    }>;
    for (const t of want)
      for (const c of t.cols)
        if (`${t.name}.${c[0]}` in LEGACY_DEFAULTS) c[3] = "*";
    expect(legacy).toBe(JSON.stringify(want));
    // The rows a writer depends on came through the migrations.
    expect(
      db.query("SELECT origin, source, embeddable FROM turns").get(),
    ).toEqual({ origin: "notification", source: "self", embeddable: 1 });
    ref.close();
    db.close();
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
