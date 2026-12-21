// R1c drift guard (deleted with TypeScript at R9): the Rust memory store
// builds memory.sqlite from app/engine/src/memory/schema_v1.sql. It must be
// exactly what dbSchema.ts creates, so a schema edit in TS before R9 fails
// here instead of forking the file. Fix: re-run
// tests/contract/record-memory-schema.ts (and bump the version if the
// change is a migration).
import { Database } from "bun:sqlite";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { ensureMemoryDbSchema } from "../src/memory/dbSchema.ts";
import { memorySchemaSql } from "./contract/record-memory-schema.ts";

const asset = readFileSync("app/engine/src/memory/schema_v1.sql", "utf8");

test("the Rust schema asset equals what dbSchema.ts creates", () => {
  expect(asset).toBe(memorySchemaSql());
});

test("replaying the asset gives the same sqlite_master and stamp as TypeScript", () => {
  const dump = (db: Database) =>
    db.query("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name").all();
  const ts = new Database(":memory:");
  ensureMemoryDbSchema(ts);
  const rs = new Database(":memory:");
  rs.exec(asset);
  expect(dump(rs)).toEqual(dump(ts));
  expect(rs.query("PRAGMA user_version").get()).toEqual(ts.query("PRAGMA user_version").get());
  // TS treats the replayed file as current: nothing left to migrate.
  ensureMemoryDbSchema(rs);
  expect(dump(rs)).toEqual(dump(ts));
});
