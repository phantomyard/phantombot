/**
 * The TypeScript engine still gives the recorded contract answers for the
 * setup command trees — `phantombot telegram|phantomchat|harness|nightly|init
 * --help` (tests/contract/, R7). The Rust port in app/engine
 * is checked against the SAME expectations in the app CI jobs, so a behaviour
 * change here that is not re-recorded (and ported) fails both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record --suite setup
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { setupSuite } from "./contract/setup.cases.ts";

describe("contract: setup (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/setup.expected.json",
    () => {
      const mismatches = check(setupSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});
