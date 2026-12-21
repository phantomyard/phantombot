// R1d drift guard (deleted with TypeScript at R9): the Rust journal
// (app/engine/src/memory/journal.rs) is tested against goldens recorded from
// journal.ts + dailyRecall.ts. Re-record into a temp dir and require the
// committed goldens to match, so a TS journal change before R9 fails here
// instead of silently forking the two engines. Fix: re-run
// `bun tests/contract/record-journal-goldens.ts` and port the change to Rust.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed journal goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "journal-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-journal-goldens.ts"], {
      env: { ...process.env, JOURNAL_GOLDENS_OUT: dir },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect(run.exitCode).toBe(0);
    for (const f of ["selection.json", "recall.json"]) {
      const fresh = readFileSync(join(dir, f), "utf8");
      const committed = readFileSync(`app/engine/tests/fixtures/journal/${f}`, "utf8");
      expect([f, fresh === committed]).toEqual([f, true]);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 60_000);
