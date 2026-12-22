/**
 * Contract cases for `phantombot group` (src/cli/group.ts, R7): the
 * PhantomChat group command tree — `add`, `remove`, `rename`, `post`.
 * Expectations: group.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution, the
 * positional `member`/`title`/`message` usage errors and the usage path's
 * colour probe) is part of this suite: the action itself — talking to the
 * principal's PhantomChat app, posting through the Nostr transport — stays
 * on the TypeScript engine until its backend is ported, so a valid invocation
 * hands over and is not a case here.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const groupSuite: Suite = {
  area: "group",
  logPrefix: "group:",
  files: () => ({}),
  cases: [
    {
      name: "group help prints the tree and each subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["group", "--help"], color: false },
        { env: PLAIN, args: () => ["group", "add", "--help"], color: false },
        { env: PLAIN, args: () => ["group", "remove", "--help"], color: false },
        { env: PLAIN, args: () => ["group", "rename", "--help"], color: false },
        { env: PLAIN, args: () => ["group", "post", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a group command's argv",
      steps: [
        { env: PLAIN, args: () => ["group", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["group", "rename", "x", "-h"], color: false },
      ],
    },
    {
      name: "a missing required positional is a usage error",
      steps: [
        { env: PLAIN, args: () => ["group", "add"], color: false },
        { env: PLAIN, args: () => ["group", "rename"], color: false },
        { env: PLAIN, args: () => ["group", "post"], color: false },
      ],
    },
    {
      name: "a bare group or an unknown subcommand prints the tree and an error",
      steps: [
        { env: PLAIN, args: () => ["group"], color: false },
        { env: PLAIN, args: () => ["group", "bogus"], color: false },
      ],
    },
    {
      name: "group usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["group", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["group", "add", "--help"], color: true },
      ],
    },
  ],
};
