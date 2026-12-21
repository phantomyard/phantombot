/**
 * Contract cases for `phantombot device` (src/cli/device.ts, R7): the
 * PhantomChat local-tools command tree (`device list`, `device call`).
 * Expectations: device.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution, the
 * required positional/flag usage errors and the usage path's colour probe) is
 * part of this suite: the actions themselves — discovering the principal's
 * PCs and running a tool through the PhantomChat app — stay on the TypeScript
 * engine until the transport is ported, so a valid invocation hands over and
 * is not a case here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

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
  ],
};
