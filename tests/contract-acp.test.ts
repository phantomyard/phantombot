/**
 * The TypeScript engine still gives the recorded contract answers for the
 * acp command trees
 * (tests/contract/, R7). The Rust port in app/engine is checked against the
 * SAME expectations in the app CI jobs, so a behaviour change here that is
 * not re-recorded (and ported) fails both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record --suite acp
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { acpSuite } from "./contract/acp.cases.ts";

describe("contract: acp (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/acp.expected.json",
    () => {
      const mismatches = check(acpSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});
