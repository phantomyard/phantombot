/**
 * Contract cases for the lifecycle command trees — `phantombot doctor`,
 * `persona` (including `persona new`) and `run`
 * (src/cli/{doctor,persona,persona-new,run}.ts, R7).
 * Expectations: lifecycle.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves
 * — the health report and repair, persona creation/import/switch, and the
 * foreground run loop — stay on the TypeScript engine until their backends
 * are ported, so a bare invocation hands over and is not a case here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const lifecycleSuite: Suite = {
  area: "lifecycle",
  logPrefix: "lifecycle:",
  files: () => ({}),
  cases: [
    {
      name: "lifecycle commands print their usage and flags",
      steps: [
        { env: PLAIN, args: () => ["doctor", "--help"], color: false },
        { env: PLAIN, args: () => ["persona", "--help"], color: false },
        { env: PLAIN, args: () => ["persona", "new", "--help"], color: false },
        { env: PLAIN, args: () => ["run", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a lifecycle argv",
      steps: [
        { env: PLAIN, args: () => ["doctor", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["persona", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["persona", "new", "--harness", "claude", "-h"], color: false },
        { env: PLAIN, args: () => ["run", "--if-not-running", "--help"], color: false },
      ],
    },
    {
      name: "lifecycle usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["doctor", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["persona", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["persona", "new", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["run", "--help"], color: true },
      ],
    },
  ],
};
