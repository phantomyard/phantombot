/**
 * Contract cases for `phantombot notify` (src/cli/notify.ts, R7): the
 * outbound notify command. Expectations: notify.expected.json, recorded from
 * the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the action itself —
 * sending to Telegram and PhantomChat — stays on the TypeScript engine until
 * its channels are ported, so a real invocation hands over and is not a case
 * here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const notifySuite: Suite = {
  area: "notify",
  logPrefix: "notify:",
  files: () => ({}),
  cases: [
    {
      name: "notify help prints its usage and flags",
      steps: [
        { env: PLAIN, args: () => ["notify", "--help"], color: false },
        { env: PLAIN, args: () => ["notify", "-h"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a notify argv",
      steps: [
        { env: PLAIN, args: () => ["notify", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["notify", "--message", "hi", "-h"], color: false },
      ],
    },
    {
      name: "notify usage is coloured only when consola colours the output",
      steps: [{ env: { FORCE_COLOR: "1" }, args: () => ["notify", "--help"], color: true }],
    },
  ],
};
