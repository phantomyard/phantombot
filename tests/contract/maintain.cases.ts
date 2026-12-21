/**
 * Contract cases for the MAINTAIN command trees — `phantombot update`,
 * `fix-signing` and `backfill-identity` (src/cli/{update,fix-signing,
 * backfill-identity}.ts, R7). Expectations: maintain.expected.json, recorded
 * from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves —
 * swapping a release, installing the macOS signing identity, filling
 * identity files — stay on the TypeScript engine until their backends are
 * ported, so a bare invocation hands over and is not a case here.
 *
 * `update` takes `--check`, `--force` and `--restart` (all default false);
 * `backfill-identity` takes `--persona` and `--dry-run` (default false).
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const maintainSuite: Suite = {
  area: "maintain",
  logPrefix: "maintain:",
  files: () => ({}),
  cases: [
    {
      name: "maintain command help prints each command's usage",
      steps: [
        { env: PLAIN, args: () => ["update", "--help"], color: false },
        { env: PLAIN, args: () => ["update", "-h"], color: false },
        { env: PLAIN, args: () => ["fix-signing", "--help"], color: false },
        { env: PLAIN, args: () => ["fix-signing", "-h"], color: false },
        { env: PLAIN, args: () => ["backfill-identity", "--help"], color: false },
        { env: PLAIN, args: () => ["backfill-identity", "-h"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a maintain command's argv",
      steps: [
        // citty resolves the named command first, then honours --help even
        // when an unknown flag or positional sits before it.
        { env: PLAIN, args: () => ["update", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["backfill-identity", "extra", "--help"], color: false },
      ],
    },
    {
      name: "maintain usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["update", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["fix-signing", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["backfill-identity", "--help"], color: true },
      ],
    },
  ],
};
