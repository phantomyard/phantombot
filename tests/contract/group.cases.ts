/**
 * Contract cases for `phantombot group` (src/cli/group.ts, R7): the
 * PhantomChat group command tree — `add`, `remove`, `rename`, `post`.
 * Expectations: group.expected.json, recorded from the TypeScript engine.
 *
 * Covers the citty tree (help output, the `--help`/`-h` resolution, the
 * positional `member`/`title`/`message` usage errors, the usage path's colour
 * probe) and every refusal the actions make before they open a relay. The
 * relay traffic itself is covered by unit tests on both sides
 * (tests/phantomchat-groupRequests.test.ts, app/engine/src/group.rs).
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };
const GROUP = "ab".repeat(48);
/** A group turn whose tier nobody vouched for. */
const UNTRUSTED = { ...PLAIN, PHANTOMBOT_CONVERSATION: `phantomchat:group:${GROUP}` };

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
    {
      name: "an untrusted turn may not change or post into a group",
      steps: [
        { env: UNTRUSTED, args: () => ["group", "add", "Kai"] },
        { env: UNTRUSTED, args: () => ["group", "remove", "Kai"] },
        { env: UNTRUSTED, args: () => ["group", "rename", "Q4 VAT"] },
        { env: UNTRUSTED, args: () => ["group", "post", "hi"] },
      ],
    },
    {
      name: "a group command needs a group",
      steps: [
        { env: PLAIN, args: () => ["group", "add", "Kai"] },
        { env: PLAIN, args: () => ["group", "post", "hi"] },
        { env: PLAIN, args: () => ["group", "rename", "x", "--group", "room"] },
      ],
    },
    {
      name: "a request is validated before it is sent",
      steps: [
        { env: PLAIN, args: () => ["group", "add", " @ ", "--group", GROUP] },
        { env: PLAIN, args: () => ["group", "rename", "\u202e \u200b", "--group", GROUP] },
        { env: PLAIN, args: () => ["group", "post", "  ", "--group", GROUP] },
      ],
    },
    {
      name: "a persona without a PhantomChat channel has no group",
      steps: [
        { env: PLAIN, args: () => ["group", "remove", "Kai", "--group", GROUP, "--persona", "ana"] },
        { env: PLAIN, args: () => ["group", "post", "hi", "--group", GROUP, "--persona", "ana"] },
      ],
    },
  ],
};
