/**
 * Contract cases for `phantombot p2p` (src/cli/p2p.ts, R7): the P2P WebRTC
 * transport command tree. Expectations: p2p.expected.json, recorded from the
 * TypeScript engine.
 *
 * Only the citty tree (help output, `--help`/`-h` resolution and the usage
 * path's colour probe) is part of this suite: the action itself — reading
 * config.toml and printing the resolved P2P settings — stays on the
 * TypeScript engine until its backend is ported, so a bare `p2p status` hands
 * over and is not a case here. A bare `p2p` with no subcommand is citty's own
 * usage + "No command specified." error, so it is.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const p2pSuite: Suite = {
  area: "p2p",
  logPrefix: "p2p:",
  files: () => ({}),
  cases: [
    {
      name: "p2p help prints the tree and the status subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["p2p", "--help"], color: false },
        { env: PLAIN, args: () => ["p2p", "-h"], color: false },
        { env: PLAIN, args: () => ["p2p", "status", "--help"], color: false },
      ],
    },
    {
      name: "a bare p2p prints the tree and the no-command error",
      steps: [
        { env: PLAIN, args: () => ["p2p"], color: false },
        { env: PLAIN, args: () => ["p2p", "bogus"], color: false },
      ],
    },
    {
      name: "p2p usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["p2p", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["p2p", "status", "--help"], color: true },
      ],
    },
  ],
};
