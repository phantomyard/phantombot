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

test("engine-only cases skip the packaged app front door, not the engines", () => {
  const ran = (impl: { argv: string[] }) =>
    rootHelpSuite.cases.filter((c) => !skipped(c, impl)).map((c) => c.name);
  const engineOnly = [
    "root --help and -h print the grouped command surface",
    "root help stays plain under colour environments",
    "root --version prints the bare version",
    "a bare root invocation with no terminal prints the root help and errors",
  ];
  const through = [
    "an unknown positional with --help still shows the root surface",
    "an unknown command prints the root help and names it",
    "a flag before the command, and a launch flag beside an unknown one",
  ];
  // The app front door answers a bare --help and --version itself and opens
  // Desktop for a bare call with no terminal, but passes any line with a
  // positional through to the engine, also when flags come first (front.rs
  // route).
  expect(ran(implOf("ph/phantomyard-ai"))).toEqual(through);
  expect(ran({ argv: ["C:\\Program Files\\Phantomyard\\phantomyard-ai.exe"] })).toEqual(through);
  expect(ran(implOf("ts"))).toEqual([...engineOnly.slice(0, 2), ...through.slice(0, 1), ...engineOnly.slice(2), ...through.slice(1)]);
  expect(ran({ argv: ["app/target/debug/phantomyard-native"] })).toEqual([
    ...engineOnly.slice(0, 2),
    ...through.slice(0, 1),
    ...engineOnly.slice(2),
    ...through.slice(1),
  ]);
});
