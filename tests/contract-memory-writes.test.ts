/**
 * The TypeScript engine still gives the recorded contract answers for
 * `phantombot memory capture` (R1 memory writes; tests/contract/memory-writes
 * .cases.ts). The Rust port in app/engine is checked against the SAME
 * expectations in the app CI jobs, so a behaviour change here that is not
 * re-recorded (and ported) fails both.
 *
 * Re-record after an intended change:
 *   bun tests/contract/run.ts --impl ts --record --suite memory-writes
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { memoryWritesSuite } from "./contract/memory-writes.cases.ts";

describe("contract: memory writes (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/memory-writes.expected.json",
    () => {
      const mismatches = check(memoryWritesSuite, implOf("ts"));
      expect(
        mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual })),
      ).toEqual([]);
    },
    600_000,
  );
});
