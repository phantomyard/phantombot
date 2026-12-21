/**
 * The TypeScript engine still gives the recorded contract answers for
 * `phantombot --help` (tests/contract/, R7). The Rust port in app/engine is
 * checked against the SAME expectations in the app CI jobs, so a behaviour
 * change here that is not re-recorded (and ported) fails both.
 *
 * Re-record after an intended change: bun tests/contract/run.ts --impl ts --record
 */

import { describe, expect, test } from "bun:test";

import { check, implOf } from "./contract/run.ts";
import { rootHelpSuite } from "./contract/root-help.cases.ts";
import { skipped } from "./contract/runner.ts";

describe("contract: root-help (TypeScript engine)", () => {
  test(
    "every case matches tests/contract/root-help.expected.json",
    () => {
      const mismatches = check(rootHelpSuite, implOf("ts"));
      expect(mismatches.map((m) => ({ case: m.case, expected: m.expected, actual: m.actual }))).toEqual([]);
    },
    600_000,
  );
});

test("bare-help cases skip the packaged app front door, not the engines", () => {
  const ran = (impl: { argv: string[] }) =>
    rootHelpSuite.cases.filter((c) => !skipped(c, impl)).map((c) => c.name);
  const bare = [
    "root --help and -h print the grouped command surface",
    "root help stays plain under colour environments",
  ];
  const unknown = "an unknown positional with --help still shows the root surface";
  // The app front door answers a bare --help itself, but passes an unknown
  // positional through to the engine (front.rs route).
  expect(ran(implOf("ph/phantomyard-ai"))).toEqual([unknown]);
  expect(ran({ argv: ["C:\\Program Files\\Phantomyard\\phantomyard-ai.exe"] })).toEqual([unknown]);
  expect(ran(implOf("ts"))).toEqual([...bare, unknown]);
  expect(ran({ argv: ["app/target/debug/phantomyard-native"] })).toEqual([...bare, unknown]);
});
