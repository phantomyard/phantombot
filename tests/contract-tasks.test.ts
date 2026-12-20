/**
 * The TypeScript engine still gives the recorded contract answers for
 * `phantombot task list|show|log` (tests/contract/, #852 tasks T1). The Rust
 * port in app/engine is checked against the SAME expectations in the app CI
 * jobs, so a behaviour change here that is not re-recorded (and ported) fails
 * both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record --suite tasks
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { tasksSuite } from "./contract/tasks.cases.ts";

describe("contract: tasks (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/tasks.expected.json",
    () => {
      const mismatches = check(tasksSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});
