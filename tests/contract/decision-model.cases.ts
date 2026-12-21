/**
 * Contract cases for `phantombot decision-model` and its deprecated alias
 * `phantombot jev` (src/cli/decision-model.ts, src/cli/jev.ts, R7).
 * Expectations: decision-model.expected.json, recorded from the TypeScript
 * engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution, the single
 * `--persona` argument and the usage path's colour probe) is part of this
 * suite: the interactive wizard stays on the TypeScript engine until its
 * backend is ported, so a bare `decision-model` / `jev` hands over and is not
 * a case here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const decisionModelSuite: Suite = {
  area: "decision-model",
  logPrefix: "decision-model:",
  files: () => ({}),
  cases: [
    {
      name: "decision-model and jev help print the same single-argument usage",
      steps: [
        { env: PLAIN, args: () => ["decision-model", "--help"], color: false },
        { env: PLAIN, args: () => ["jev", "--help"], color: false },
        { env: PLAIN, args: () => ["decision-model", "-h"], color: false },
      ],
    },
    {
      name: "help wins anywhere in the argv",
      steps: [
        { env: PLAIN, args: () => ["decision-model", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["jev", "extra", "-h"], color: false },
      ],
    },
    {
      name: "decision-model usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["decision-model", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["jev", "--help"], color: true },
      ],
    },
  ],
};
