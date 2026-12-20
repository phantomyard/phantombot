/**
 * The search index carries ONE schema version for the whole file (#852 S3
 * memory, D; invariant 103), in SQLite's `user_version`.
 *
 * Only TypeScript writes the index; the Rust engine searches it only when the
 * stamp is exactly the number it was built for (app/engine/src/memory/index.rs).
 * The pinned shape is the anti-drift gate: change any table, column or index
 * and the hash stops matching until MEMORY_INDEX_SCHEMA_VERSION is bumped and
 * the new hash is ADDED (old entries never change), with index.rs moving too.
 */
import { describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import {
  MEMORY_INDEX_SCHEMA_VERSION,
  MemoryIndex,
  NOTES_SCHEMA_VERSION,
  TURN_SCHEMA_VERSION,
} from "../src/lib/memoryIndex.ts";
import { shape } from "./helpers/sqliteShape.ts";

/** sha256 of {@link shape} per released version. Append; never edit. */
const SHAPES: Record<number, string> = {
  1: "da39e76b28626f278c20a4b37b97bf5ece728b3fa4457116127a5d1d1ccb1d87",
};

const hash = (s: string) => createHash("sha256").update(s).digest("hex");
const version = (db: Database) =>
  (db.query("PRAGMA user_version").get() as { user_version: number }).user_version;

function fresh(): Database {
  const db = new Database(":memory:");
  new MemoryIndex(db);
  return db;
}

const rust = readFileSync(
  join(import.meta.dir, "..", "app", "engine", "src", "memory", "index.rs"),
  "utf8",
);

describe("memory index schema version", () => {
  test("a fresh index is stamped with the current version", () => {
    const db = fresh();
    expect(version(db)).toBe(MEMORY_INDEX_SCHEMA_VERSION);
    db.close();
  });

  test("the schema matches the shape pinned for this version", () => {
    const db = fresh();
    const got = hash(shape(db));
    db.close();
    // Failing here means the index schema changed. Bump
    // MEMORY_INDEX_SCHEMA_VERSION (and index.rs), then ADD the printed hash
    // under the new number. Do not edit an existing entry.
    expect({ version: MEMORY_INDEX_SCHEMA_VERSION, hash: got }).toEqual({
      version: MEMORY_INDEX_SCHEMA_VERSION,
      hash: SHAPES[MEMORY_INDEX_SCHEMA_VERSION] ?? "(none pinned)",
    });
  });

  test("the Rust engine expects the same versions", () => {
    const num = (re: RegExp) => Number(rust.match(re)?.[1]);
    expect(num(/pub const MEMORY_INDEX_SCHEMA_VERSION: i64 = (\d+);/)).toBe(MEMORY_INDEX_SCHEMA_VERSION);
    expect(num(/const NOTES_SCHEMA_VERSION: &str = "(\d+)";/)).toBe(NOTES_SCHEMA_VERSION);
    expect(num(/const TURN_SCHEMA_VERSION: &str = "(\d+)";/)).toBe(TURN_SCHEMA_VERSION);
  });

  test("a pre-versioning index self-heals to exactly the fresh shape and is stamped", () => {
    // The oldest layout the self-heals still handle: notes with one content
    // column, no meta, no note_links, no files.virtual, turn_docs without
    // provenance, embeddings without space provenance.
    const db = new Database(":memory:");
    db.exec(`
      CREATE VIRTUAL TABLE notes USING fts5(path UNINDEXED, scope UNINDEXED, content, tokenize = 'porter unicode61');
      CREATE TABLE files (path TEXT PRIMARY KEY, scope TEXT NOT NULL, mtime_ms INTEGER NOT NULL,
        size INTEGER NOT NULL, indexed_at TEXT NOT NULL);
      INSERT INTO files VALUES ('kb/a.md', 'kb', 1, 1, 't');
      CREATE TABLE note_embeddings (path TEXT NOT NULL, chunk_idx INTEGER NOT NULL, vec BLOB NOT NULL,
        text_sha TEXT NOT NULL, embedded_at TEXT NOT NULL, PRIMARY KEY (path, chunk_idx));
      INSERT INTO note_embeddings VALUES ('kb/a.md', 0, x'0000803f', 's', 't');
      CREATE VIRTUAL TABLE turn_docs USING fts5(path UNINDEXED, persona UNINDEXED, conversation UNINDEXED,
        role UNINDEXED, turn_id UNINDEXED, content, tokenize = 'porter unicode61');
      INSERT INTO turn_docs VALUES ('turns/p/c/1', 'p', 'c', 'user', 1, 'hello');
      CREATE TABLE turn_embeddings (path TEXT PRIMARY KEY, vec BLOB NOT NULL, text_sha TEXT NOT NULL,
        embedded_at TEXT NOT NULL);
      CREATE TABLE turn_index_state (persona TEXT NOT NULL, conversation TEXT NOT NULL,
        last_turn_id INTEGER NOT NULL, user_turns_indexed INTEGER NOT NULL, indexed_at TEXT NOT NULL,
        PRIMARY KEY (persona, conversation));
    `);
    expect(version(db)).toBe(0);
    new MemoryIndex(db);
    expect(version(db)).toBe(MEMORY_INDEX_SCHEMA_VERSION);
    const ref = fresh();
    expect(shape(db)).toBe(shape(ref));
    // The vectors survived (they are not cheaply rebuildable).
    expect((db.query("SELECT count(*) AS n FROM note_embeddings").get() as { n: number }).n).toBe(1);
    ref.close();
    db.close();
  });

  test("the stamp never goes down (a rollback keeps a newer file out of Rust's hands)", () => {
    const db = new Database(":memory:");
    db.exec(`PRAGMA user_version = ${MEMORY_INDEX_SCHEMA_VERSION + 5}`);
    new MemoryIndex(db);
    expect(version(db)).toBe(MEMORY_INDEX_SCHEMA_VERSION + 5);
    db.close();
  });
});
