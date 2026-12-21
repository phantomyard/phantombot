/**
 * Contract cases for `phantombot acp` (src/cli/acp.ts, R7): the ACP command
 * tree (`acp` + `acp install zed|jetbrains|vscode|opencode`). Expectations:
 * acp.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves —
 * the stdio ACP server and the editor integrations — stay on the TypeScript
 * engine until their backends are ported, so a real invocation hands over and
 * is not a case here (a bare `acp` starts the stdio server, so it is not one
 * either). `acp install` with no subcommand has no run handler, so citty's
 * own usage + "No command specified." error is.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const acpSuite: Suite = {
  area: "acp",
  logPrefix: "acp:",
  files: () => ({}),
  cases: [
    {
      name: "acp help prints the tree and every install subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["acp", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "-h"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "zed", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "jetbrains", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "vscode", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "opencode", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in an acp command's argv",
      steps: [
        { env: PLAIN, args: () => ["acp", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "vscode", "--force", "--help"], color: false },
      ],
    },
    {
      name: "a bare acp install prints the install tree and the no-command error",
      steps: [
        { env: PLAIN, args: () => ["acp", "install"], color: false },
        { env: PLAIN, args: () => ["acp", "install", "bogus"], color: false },
      ],
    },
    {
      name: "acp usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["acp", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["acp", "install", "vscode", "--help"], color: true },
      ],
    },
  ],
};
