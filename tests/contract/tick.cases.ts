/**
 * Contract cases for the `tick` command tree — `phantombot tick` (src/cli/
 * tick.ts, R7). Expectations: tick.expected.json, recorded from the
 * TypeScript engine.
 *
 * `tick` is the one R7 command tree whose action already runs natively (R4's
 * tick entry), so this suite covers its help and `--help`/`-h` resolution
 * only: a plain `tick` or `tick --run-task <id>` runs the host tick — the
 * tick contract lives in the tasks suite, and a case that ran it here would
 * fire real scheduled tasks.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const tickSuite: Suite = {
  area: "tick",
  logPrefix: "tick:",
  files: () => ({}),
  cases: [
    {
      name: "tick help prints the command usage",
      steps: [
        { env: PLAIN, args: () => ["tick", "--help"], color: false },
        { env: PLAIN, args: () => ["tick", "-h"], color: false },
      ],
    },
    {
      name: "help wins anywhere in tick's argv",
      steps: [{ env: PLAIN, args: () => ["tick", "--bogus", "--help"], color: false }],
    },
    {
      name: "tick usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["tick", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["tick", "--help"], color: true },
      ],
    },
  ],
};
