// R1e part 2 drift guard (deleted with TypeScript at R9): the Rust embed job
// (app/engine/src/memory/embed_job.rs) and turn indexer
// (app/engine/src/memory/turn_index.rs) are tested against goldens recorded
// from src/lib/embedJob.ts and src/orchestrator/turnIndexer.ts. Re-record into
// a temp dir and require the committed files to match, so a TS change before
// R9 fails here instead of silently forking the two engines. Fix: re-run the
// recorder and port the change to Rust.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed embed-job goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "embed-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-embed-goldens.ts"], {
      env: { ...process.env, EMBED_GOLDENS_OUT: dir },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect([run.exitCode, run.stderr.toString()]).toEqual([0, ""]);
    const fresh = readFileSync(join(dir, "embed.json"), "utf8");
    expect(fresh === readFileSync("app/engine/tests/fixtures/embed/embed.json", "utf8")).toBe(true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 120_000);

test("committed turn-index goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "turnindex-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-turnindex-goldens.ts"], {
      env: { ...process.env, TURNINDEX_GOLDENS_OUT: dir, PHANTOMBOT_LOG_LEVEL: "error" },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect([run.exitCode, run.stderr.toString()]).toEqual([0, ""]);
    const fresh = readFileSync(join(dir, "turns.json"), "utf8");
    expect(fresh === readFileSync("app/engine/tests/fixtures/turnindex/turns.json", "utf8")).toBe(true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 120_000);
