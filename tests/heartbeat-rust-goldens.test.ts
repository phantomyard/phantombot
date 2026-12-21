// R1e part 3 drift guard (deleted with TypeScript at R9): the Rust heartbeat
// and nightly mechanical steps (app/engine/src/memory/{drawer_ingest,
// drawer_export,drawer_sync,drawer_retire,drawer_index,journal_ingest,
// journal_render,heartbeat,nightly_maintenance}.rs) are tested against goldens
// recorded from the TypeScript. Re-record into a temp dir and require the
// committed goldens to match, so a TS change before R9 fails here instead of
// silently forking the two engines.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed heartbeat goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "heartbeat-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-heartbeat-goldens.ts"], {
      env: { ...process.env, HEARTBEAT_GOLDENS_OUT: dir },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect(run.exitCode).toBe(0);
    for (const f of ["drawer.json", "journal.json", "heartbeat.json"]) {
      const fresh = readFileSync(join(dir, f), "utf8");
      const committed = readFileSync(`app/engine/tests/fixtures/heartbeat/${f}`, "utf8");
      expect([f, fresh === committed]).toEqual([f, true]);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 60_000);
