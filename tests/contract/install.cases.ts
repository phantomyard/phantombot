/**
 * Contract cases for the HOST SERVICE command trees — `phantombot install`
 * and `phantombot uninstall` (src/cli/{install,uninstall}.ts, R7).
 * Expectations: install.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves —
 * writing the systemd / launchd / Task Scheduler units and the shell
 * completion wiring — stay on the TypeScript engine until their backends are
 * ported, so a bare invocation hands over and is not a case here.
 *
 * `install` takes `--run-logged-off`, `--boot`, `--interactive`, `--login`,
 * `--windows-password` and `--dryrun` (aliased `dry-run`); `uninstall` takes
 * no arguments.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const installSuite: Suite = {
  area: "install",
  logPrefix: "install:",
  files: () => ({}),
  cases: [
    {
      name: "host service command help prints each command's usage",
      steps: [
        { env: PLAIN, args: () => ["install", "--help"], color: false },
        { env: PLAIN, args: () => ["install", "-h"], color: false },
        { env: PLAIN, args: () => ["uninstall", "--help"], color: false },
        { env: PLAIN, args: () => ["uninstall", "-h"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a host service command's argv",
      steps: [
        // citty resolves the named command first, then honours --help even
        // when an unknown flag or positional sits before it.
        { env: PLAIN, args: () => ["install", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["uninstall", "extra", "--help"], color: false },
      ],
    },
    {
      name: "host service usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["install", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["uninstall", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["install", "--help"], color: true },
      ],
    },
  ],
};
