/**
 * Contract cases for the setup command trees — `phantombot telegram`,
 * `phantomchat`, `harness`, `nightly` and `init`
 * (src/cli/{telegram,phantomchat,harness,nightly,init}.ts, R7).
 * Expectations: setup.expected.json, recorded from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution and the
 * usage path's colour probe) is part of this suite: the actions themselves —
 * the Telegram and Nostr channel wizards, the harness probe and the setup
 * wizard — stay on the TypeScript engine until their backends are ported, so a
 * bare invocation hands over and is not a case here. (`nightly` runs natively
 * on Rust already: `nightly_cli` over `turn::nightly_driver`.)
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const setupSuite: Suite = {
  area: "setup",
  logPrefix: "setup:",
  files: () => ({}),
  cases: [
    {
      name: "setup commands print their usage and flags",
      steps: [
        { env: PLAIN, args: () => ["telegram", "--help"], color: false },
        { env: PLAIN, args: () => ["phantomchat", "--help"], color: false },
        { env: PLAIN, args: () => ["harness", "--help"], color: false },
        { env: PLAIN, args: () => ["nightly", "--help"], color: false },
        { env: PLAIN, args: () => ["init", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in a setup argv",
      steps: [
        { env: PLAIN, args: () => ["telegram", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["phantomchat", "--allow", "npub1x", "-h"], color: false },
        { env: PLAIN, args: () => ["harness", "--dry-run", "--help"], color: false },
        { env: PLAIN, args: () => ["nightly", "--date", "2026-12-21", "-h"], color: false },
        { env: PLAIN, args: () => ["init", "extra", "--help"], color: false },
      ],
    },
    {
      name: "a boolean alias and a dashed flag both show up in harness usage",
      steps: [
        { env: PLAIN, args: () => ["harness", "--dryrun", "--check", "--help"], color: false },
        { env: PLAIN, args: () => ["phantomchat", "--persona", "kai", "--list", "--help"], color: false },
      ],
    },
    {
      name: "setup usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["telegram", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["phantomchat", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["harness", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["nightly", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["init", "--help"], color: true },
      ],
    },
  ],
};
