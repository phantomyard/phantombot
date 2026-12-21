// R1e drift guard (deleted with TypeScript at R9): the Rust index writer
// (app/engine/src/memory/index_write.rs, okf.rs) is tested against goldens
// recorded from memoryIndex.ts + okf.ts, and runs the SCHEMA literal copied
// from memoryIndex.ts. Re-record into a temp dir and require the committed
// files to match, so a TS index change before R9 fails here instead of
// silently forking the two engines. Fix: re-run
// `bun tests/contract/record-index-goldens.ts` and port the change to Rust.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed index goldens and schema equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "index-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-index-goldens.ts"], {
      env: { ...process.env, INDEX_GOLDENS_OUT: dir, INDEX_SCHEMA_OUT: join(dir, "index_schema.sql") },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect([run.exitCode, run.stderr.toString()]).toEqual([0, ""]);
    for (const [f, committed] of [
      ["okf.json", "app/engine/tests/fixtures/index/okf.json"],
      ["writer.json", "app/engine/tests/fixtures/index/writer.json"],
      ["index_schema.sql", "app/engine/src/memory/index_schema.sql"],
    ] as const) {
      const fresh = readFileSync(join(dir, f), "utf8");
      expect([f, fresh === readFileSync(committed, "utf8")]).toEqual([f, true]);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 60_000);
