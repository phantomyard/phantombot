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
  1: "3ec6ba1318bbc0599c926c9f2c5f721615370716c04757431d8d1bf18d3e8597",
};

/**
 * The file's shape, independent of column ORDER and of DDL whitespace: an
 * ALTER appends a column to the stored CREATE statement differently from a
 * fresh CREATE, and the two must count as the same schema. It covers every
 * semantic a writer can trip over: columns (incl. hidden/generated), CHECK
 * constraints, column collations, foreign keys, WITHOUT ROWID / STRICT,
 * indexes (columns, order, collation, uniqueness, partial predicate), and
 * any trigger or view.
 */
function shape(db: Database): string {
  const objects = db
    .query(
      "SELECT type, name, tbl_name, sql FROM sqlite_master " +
        "WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .all() as Array<{ type: string; name: string; tbl_name: string; sql: string | null }>;
  const sqlOf = new Map(objects.map((o) => [o.name, o.sql ?? ""]));
  const tables = objects.filter((o) => o.type === "table");
  const out = tables.map(({ name }) => {
    const meta = db
      .query("SELECT wr, strict FROM pragma_table_list WHERE name = ?")
      .get(name) as { wr: number; strict: number } | null;
    const defs = tableDefs(sqlOf.get(name) ?? "");
    const collate = new Map<string, string>();
    for (const d of defs) {
      const m = d.match(/^"?(\w+)"?\s.*\bcollate\s+(\w+)/);
      if (m && !/^(constraint|primary|unique|check|foreign)\b/.test(d))
        collate.set(m[1] ?? "", m[2] ?? "");
    }
    const cols = (
      db.query(`PRAGMA table_xinfo("${name}")`).all() as Array<{
        name: string;
        type: string;
        notnull: number;
        dflt_value: string | null;
        pk: number;
        hidden: number;
      }>
    )
      .map((c) => [
        c.name,
        c.type,
        c.notnull,
        c.dflt_value,
        c.pk,
        c.hidden,
        collate.get(c.name.toLowerCase()) ?? null,
      ])
      .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
    const checks = defs.flatMap(checkClauses).sort();
    const fks = Object.values(
      (
        db.query(`PRAGMA foreign_key_list("${name}")`).all() as Array<{
          id: number;
          seq: number;
          table: string;
          from: string;
          to: string | null;
          on_update: string;
          on_delete: string;
          match: string;
        }>
      ).reduce<Record<number, string[]>>((acc, f) => {
        (acc[f.id] ??= [`${f.table}|${f.on_update}|${f.on_delete}|${f.match}`])[
          f.seq + 1
        ] = `${f.from}->${f.to}`;
        return acc;
      }, {}),
    )
      .map((g) => g.join(";"))
      .sort();
    const indexes = (
      db.query(`PRAGMA index_list("${name}")`).all() as Array<{
        name: string;
        unique: number;
        origin: string;
        partial: number;
      }>
    )
      .map((ix) => {
        const on = (
          db.query(`PRAGMA index_xinfo("${ix.name}")`).all() as Array<{
            name: string | null;
            desc: number;
            coll: string | null;
            key: number;
          }>
        )
          .filter((c) => c.key === 1)
          .map((c) => `${c.name}${c.desc ? " DESC" : ""} ${c.coll}`);
        // Autoindex names are positional (sqlite_autoindex_<t>_N); key them
        // by what they cover instead.
        const label = ix.origin === "c" ? ix.name : ix.origin;
        const where = ix.partial
          ? norm((sqlOf.get(ix.name) ?? "").replace(/^[\s\S]*?\bWHERE\b/i, ""))
          : null;
        return [label, ix.unique, on.join(","), where];
      })
      .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
    return { name, wr: meta?.wr ?? 0, strict: meta?.strict ?? 0, cols, checks, fks, indexes };
  });
  const other = objects
    .filter((o) => o.type === "trigger" || o.type === "view")
    .map((o) => [o.type, o.name, norm(o.sql ?? "")]);
  return JSON.stringify(other.length ? { tables: out, other } : out);
}

/** Lower-cased, comment-free, whitespace-insensitive SQL (string literals kept). */
function norm(sql: string): string {
  let out = "";
  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i];
    if (ch === "'") {
      const j = sql.indexOf("'", i + 1);
      const end = j < 0 ? sql.length : j + 1;
      out += sql.slice(i, end);
      i = end - 1;
    } else if (ch === "-" && sql[i + 1] === "-") {
      while (i < sql.length && sql[i] !== "\n") i++;
      out += " ";
    } else if (ch === "/" && sql[i + 1] === "*") {
      const j = sql.indexOf("*/", i + 2);
      i = j < 0 ? sql.length : j + 1;
      out += " ";
    } else out += (ch ?? "").toLowerCase();
  }
  return out
    .replace(/\s+/g, " ")
    .replace(/\s*([(),=<>])\s*/g, "$1")
    .trim();
}

/** The top-level column/constraint definitions of a CREATE TABLE, normalised. */
function tableDefs(sql: string): string[] {
  const s = norm(sql);
  const open = s.indexOf("(");
  if (open < 0) return [];
  const defs: string[] = [];
  let depth = 0;
  let cur = "";
  let inStr = false;
  for (let i = open + 1; i < s.length; i++) {
    const ch = s[i];
    if (ch === "'") inStr = !inStr;
    if (!inStr && ch === "(") depth++;
    if (!inStr && ch === ")") {
      if (depth === 0) break;
      depth--;
    }
    if (!inStr && depth === 0 && ch === ",") {
      defs.push(cur.trim());
      cur = "";
    } else cur += ch;
  }
  if (cur.trim()) defs.push(cur.trim());
  return defs;
}

/** Every CHECK(...) inside one definition, keyed by the column it sits on. */
function checkClauses(def: string): string[] {
  const owner = /^(constraint|primary|unique|check|foreign)\b/.test(def)
    ? "<table>"
    : (def.match(/^"?(\w+)"?/)?.[1] ?? "?");
  const found: string[] = [];
  const re = /\bcheck\(/g;
  for (let m = re.exec(def); m; m = re.exec(def)) {
    let depth = 0;
    let inStr = false;
    let j = m.index + m[0].length - 1;
    for (; j < def.length; j++) {
      if (def[j] === "'") inStr = !inStr;
      if (inStr) continue;
      if (def[j] === "(") depth++;
      if (def[j] === ")" && --depth === 0) break;
    }
    found.push(`${owner}:${def.slice(m.index + 5, j + 1)}`);
  }
  return found;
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
    cols: Array<Array<string | number | null>>;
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
      cols: Array<Array<string | number | null>>;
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
