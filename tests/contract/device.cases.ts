/**
 * Contract cases for `phantombot device` (src/cli/device.ts, R7): the
 * PhantomChat local-tools command tree (`device list`, `device call`).
 * Expectations: device.expected.json, recorded from the TypeScript engine.
 *
 * Covers the citty tree (help output, the `--help`/`-h` resolution, the
 * required positional/flag usage errors, the usage path's colour probe) and
 * every refusal the actions make before they open a relay. The relay traffic
 * itself is covered by unit tests on both sides
 * (tests/phantomchat-localTools.test.ts, app/engine/src/device.rs).
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };
/** A harness turn whose tier nobody vouched for. */
const UNTRUSTED = { ...PLAIN, PHANTOMBOT_TURN_ID: "t-1" };

export const deviceSuite: Suite = {
  area: "device",
  logPrefix: "device:",
  files: () => ({}),
  cases: [
    {
      name: "device help prints the tree and each subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["device", "--help"], color: false },
        { env: PLAIN, args: () => ["device", "-h"], color: false },
        { env: PLAIN, args: () => ["device", "list", "--help"], color: false },
        { env: PLAIN, args: () => ["device", "call", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a device command's argv",
      steps: [
        { env: PLAIN, args: () => ["device", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["device", "call", "pc", "bash", "--args", "{}", "-h"], color: false },
      ],
    },
    {
      name: "a missing required positional or flag is a usage error",
      steps: [
        { env: PLAIN, args: () => ["device", "call"], color: false },
        { env: PLAIN, args: () => ["device", "call", "pc"], color: false },
        { env: PLAIN, args: () => ["device", "call", "pc", "bash"], color: false },
      ],
    },
    {
      name: "a bare device or an unknown subcommand prints the tree and an error",
      steps: [
        { env: PLAIN, args: () => ["device"], color: false },
        { env: PLAIN, args: () => ["device", "bogus"], color: false },
      ],
    },
    {
      name: "device usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["device", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["device", "call", "--help"], color: true },
      ],
    },
    {
      name: "an untrusted turn may not use the principal's PC",
      steps: [
        { env: UNTRUSTED, args: () => ["device", "list"] },
        { env: UNTRUSTED, args: () => ["device", "call", "pc", "bash", "--args", "{}"] },
      ],
    },
    {
      name: "call checks its JSON and timeout before anything else",
      steps: [
        { env: UNTRUSTED, args: () => ["device", "call", "pc", "bash", "--args", "{nope"] },
        { env: UNTRUSTED, args: () => ["device", "call", "pc", "bash", "--args", "{}", "--timeout", "0"] },
        { env: UNTRUSTED, args: () => ["device", "call", "pc", "bash", "--args", "{}", "--timeout", "601"] },
        { env: UNTRUSTED, args: () => ["device", "call", "pc", "bash", "--args", "{}", "--timeout", "soon"] },
      ],
    },
    {
      name: "a persona without a PhantomChat channel has no device",
      steps: [
        { env: PLAIN, args: () => ["device", "list", "--persona", "ana"] },
        { env: { ...PLAIN, PHANTOMBOT_PERSONA: "kai" }, args: () => ["device", "call", "pc", "bash", "--args", "{}"] },
      ],
    },
  ],
};
