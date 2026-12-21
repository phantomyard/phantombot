/**
 * The TypeScript engine still gives the recorded contract answers for the
 * p2p command trees
 * (tests/contract/, R7). The Rust port in app/engine is checked against the
 * SAME expectations in the app CI jobs, so a behaviour change here that is
 * not re-recorded (and ported) fails both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record --suite p2p
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { p2pSuite } from "./contract/p2p.cases.ts";

describe("contract: p2p (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/p2p.expected.json",
    () => {
      const mismatches = check(p2pSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});
