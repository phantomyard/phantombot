/**
 * Contract cases for the service command trees — `phantombot logs`,
 * `start`, `stop` and `restart` (src/cli/{logs,start,stop,restart}.ts, R7).
 * Expectations: service.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the action itself — the
 * log tailer and the host service manager — stays on the TypeScript engine
 * until its backend is ported, so a bare `logs`/`start`/`stop`/`restart`
 * hands over and is not a case here.
 *
 * `logs` is the one service command with arguments: `--follow` defaults to
 * true and `--lines` to "50", which citty renders as `--no-follow` and
 * `--lines="50"` in the usage table.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const serviceSuite: Suite = {
  area: "service",
  logPrefix: "service:",
  files: () => ({}),
  cases: [
    {
      name: "service command help prints each command's usage",
      steps: [
        { env: PLAIN, args: () => ["logs", "--help"], color: false },
        { env: PLAIN, args: () => ["logs", "-h"], color: false },
        { env: PLAIN, args: () => ["start", "--help"], color: false },
        { env: PLAIN, args: () => ["stop", "--help"], color: false },
        { env: PLAIN, args: () => ["restart", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a service command's argv",
      steps: [
        // citty resolves the named command first, then honours --help even
        // when an unknown flag or positional sits before it.
        { env: PLAIN, args: () => ["logs", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["start", "extra", "--help"], color: false },
      ],
    },
    {
      name: "service usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["start", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["logs", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["restart", "--help"], color: true },
      ],
    },
  ],
};
