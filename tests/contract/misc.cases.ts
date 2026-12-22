/**
 * Contract cases for the one-shot and configuration command trees —
 * `phantombot ask`, `browser`, `embedding`, `heartbeat` and `voice`
 * (src/cli/{ask,browser,embedding,heartbeat,voice}.ts, R7).
 * Expectations: misc.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves —
 * a harness turn, the Chrome browser worker, the embedding and voice setups
 * and the mechanical heartbeat — stay on the TypeScript engine until their
 * backends are ported, so a bare invocation hands over and is not a case
 * here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const miscSuite: Suite = {
  area: "misc",
  logPrefix: "misc:",
  files: () => ({}),
  cases: [
    {
      name: "one-shot and configuration commands print their usage and flags",
      steps: [
        { env: PLAIN, args: () => ["ask", "--help"], color: false },
        { env: PLAIN, args: () => ["ask", "-h"], color: false },
        { env: PLAIN, args: () => ["browser", "--help"], color: false },
        { env: PLAIN, args: () => ["embedding", "--help"], color: false },
        { env: PLAIN, args: () => ["heartbeat", "--help"], color: false },
        { env: PLAIN, args: () => ["voice", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a one-shot or configuration argv",
      steps: [
        { env: PLAIN, args: () => ["ask", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["browser", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["voice", "--persona", "max", "-h"], color: false },
        { env: PLAIN, args: () => ["heartbeat", "extra", "--help"], color: false },
      ],
    },
    {
      name: "one-shot usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["ask", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["browser", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["voice", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["heartbeat", "--help"], color: true },
      ],
    },
  ],
};
