/**
 * The TypeScript engine still gives the recorded contract answers for
 * `phantombot vault` (tests/contract/, app/PLAN.md S3). The Rust port in
 * app/engine is checked against the SAME expectations in the app CI jobs, so
 * a behaviour change here that is not re-recorded (and ported) fails both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { vaultSuite } from "./contract/vault.cases.ts";

describe("contract: vault (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/vault.expected.json",
    () => {
      const mismatches = check(vaultSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});
