// R2 drift guard (deleted with TypeScript at R9): the Rust schedule parser
// (app/engine/src/schedule.rs) is tested against goldens recorded from
// src/lib/scheduleParser.ts. Re-record into a temp dir and require the
// committed goldens to match, so a TS change before R9 fails here instead of
// silently forking the two engines. Fix: re-run
// `TZ=Europe/Amsterdam bun tests/contract/record-schedule-goldens.ts` and
// port the change to Rust.
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("committed schedule goldens equal a fresh TypeScript recording", () => {
  const dir = mkdtempSync(join(tmpdir(), "schedule-goldens-"));
  try {
    const run = Bun.spawnSync([process.execPath, "tests/contract/record-schedule-goldens.ts"], {
      env: { ...process.env, TZ: "Europe/Amsterdam", PHANTOMBOT_TZ: "", SCHEDULE_GOLDENS_OUT: dir },
      stderr: "pipe",
      stdout: "pipe",
    });
    expect(run.exitCode).toBe(0);
    const fresh = readFileSync(join(dir, "schedule.json"), "utf8");
    const committed = readFileSync("app/engine/tests/fixtures/schedule/schedule.json", "utf8");
    expect(fresh === committed).toBe(true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 60_000);
