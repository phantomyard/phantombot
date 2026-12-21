// R1d drift guard (deleted with TypeScript at R9): the Rust drawers
// (app/engine/src/memory/drawers.rs) are tested against goldens recorded from
// drawers.ts + drawerRelevance.ts + standingMemory.ts. Re-record into a temp
// dir and require the committed goldens to match, so a TS drawer change before
// R9 fails here instead of silently forking the two engines. Fix: re-run
// `bun tests/contract/record-drawer-goldens.ts` and port the change to Rust.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed drawer goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "drawer-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-drawer-goldens.ts"], {
      env: { ...process.env, DRAWER_GOLDENS_OUT: dir },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect(run.exitCode).toBe(0);
    for (const f of ["drawers.json", "standing.json"]) {
      const fresh = readFileSync(join(dir, f), "utf8");
      const committed = readFileSync(`app/engine/tests/fixtures/drawers/${f}`, "utf8");
      expect([f, fresh === committed]).toEqual([f, true]);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 60_000);
