/**
 * Contract cases for `phantombot workspace lock|unlock|status` (#405), the
 * first area ported to Rust (S2). Expectations: workspace.expected.json,
 * recorded from the TypeScript engine.
 *
 * Every rule in lib/workspaceLock.ts that someone outside could observe has
 * a case: the messages and exit codes, re-entrant claims, turn-based
 * liveness through the #404 registry (running, finished, crashed, unknown,
 * recycled pid), the one-hour age ceiling, owner-only release, the guard
 * tickets (live, dead, ownerless young and old), pruning of stale and corrupt
 * records, fail-open on an unwritable directory, and the env toggles.
 *
 * Not here: `NODE_ENV=test` turning locks off. Only the source tree does that;
 * `bun build --compile` bakes `NODE_ENV` in, so neither the phantombot release
 * nor the app's built-in engine reacts to it, and the Rust port matches them.
 */

import { chmodSync } from "node:fs";

import type { Suite } from "./runner.ts";

const TURN = (id: string) => ({ PHANTOMBOT_TURN_ID: id });
/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const workspaceSuite: Suite = {
  area: "workspace",
  logPrefix: "workspaceLock:",
  cases: [
    {
      name: "lock, list, query and release a fresh workspace",
      steps: [
        { args: (c) => ["workspace", "lock", c.ws("a"), "--purpose", "fix the tests"] },
        { args: () => ["workspace", "status"] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: (c) => ["workspace", "unlock", c.ws("a")] },
        { args: () => ["workspace", "status"] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
      ],
    },
    {
      name: "relative and unnormalised paths are one lock",
      steps: [
        { cwd: "ws/rel", args: () => ["workspace", "lock", "../rel/./"] },
        { args: (c) => ["workspace", "status", `${c.ws("rel")}/`] },
        { cwd: "ws", args: () => ["workspace", "unlock", "rel"] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "the caller's persona, conversation and turn are recorded",
      steps: [
        {
          env: { PHANTOMBOT_PERSONA: "  lena ", PHANTOMBOT_CONVERSATION: "phantomchat:group:abc", ...TURN("t-1") },
          args: (c) => ["workspace", "lock", c.ws("a")],
        },
        { env: { PHANTOMBOT_PERSONA: "lena" }, args: (c) => ["workspace", "lock", c.ws("b"), "--persona=jake", "--purpose=review"] },
        { env: { PHANTOMBOT_PERSONA: " ", PHANTOMBOT_CONVERSATION: "" }, args: (c) => ["workspace", "lock", c.ws("c")] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "a running turn can re-claim its own workspace",
      setup: (c) => c.seedTurn("t-1", "running"),
      steps: [
        { env: TURN("t-1"), args: (c) => ["workspace", "lock", c.ws("a"), "--purpose", "first"] },
        { env: TURN("t-1"), args: (c) => ["workspace", "lock", c.ws("a"), "--purpose", "second"] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
      ],
    },
    {
      name: "a claim held by a running turn refuses everyone else",
      setup: (c) => {
        c.seedTurn("t-1", "running");
        c.seedLock("a", { turn_id: "t-1", purpose: "rebase onto main" });
      },
      steps: [
        { env: TURN("t-2"), args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "a finished turn's claim is taken over",
      setup: (c) => {
        c.seedTurn("t-1", "finished");
        c.seedLock("a", { turn_id: "t-1" });
      },
      steps: [
        { env: TURN("t-2"), args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
      ],
    },
    {
      name: "a crashed turn's claim is free, and status prunes it",
      setup: (c) => {
        c.seedTurn("t-1", "dead");
        c.seedTurn("t-old", "expired");
        c.seedLock("a", { turn_id: "t-1" });
      },
      steps: [
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: () => ["workspace", "status"] },
        { args: (c) => ["workspace", "lock", c.ws("a")] },
      ],
    },
    {
      name: "a turn whose pid was recycled is not running",
      setup: (c) => {
        c.write(
          c.turnDir,
          "t-1.json",
          JSON.stringify({
            id: "t-1",
            persona: "kai",
            conversation: "x",
            origin: "channel",
            pid: process.pid,
            pid_start: "not-the-real-start",
            started_at: c.iso(60_000),
          }),
        );
        c.seedLock("a", { turn_id: "t-1" });
      },
      steps: [{ args: (c) => ["workspace", "lock", c.ws("a")] }],
    },
    {
      name: "a turn the registry does not know is held until an hour passes",
      setup: (c) => {
        c.seedLock("a", { turn_id: "ghost" }, 30 * 60_000);
        c.seedLock("b", { turn_id: "ghost" }, 61 * 60_000);
        c.seedLock("c", {}, 59 * 60_000);
      },
      steps: [
        { args: () => ["workspace", "status"] },
        { args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "lock", c.ws("b")] },
        { args: (c) => ["workspace", "lock", c.ws("c")] },
      ],
    },
    {
      name: "with the registry off, a finished turn's claim stays held by age",
      setup: (c) => {
        c.seedTurn("t-1", "finished");
        c.seedLock("a", { turn_id: "t-1" });
      },
      steps: [
        { env: { PHANTOMBOT_TURN_REGISTRY: "off" }, args: (c) => ["workspace", "lock", c.ws("a")] },
        { env: { PHANTOMBOT_TURN_REGISTRY: "yes" }, args: (c) => ["workspace", "lock", c.ws("a")] },
      ],
    },
    {
      name: "only the holding turn (or --force) may release",
      setup: (c) => {
        c.seedTurn("t-1", "running");
        c.seedLock("a", { turn_id: "t-1" });
        c.seedLock("b", { turn_id: "t-1" });
        c.seedLock("c");
      },
      steps: [
        { args: (c) => ["workspace", "unlock", c.ws("a")] },
        { env: TURN("t-2"), args: (c) => ["workspace", "unlock", c.ws("a")] },
        { env: TURN("t-1"), args: (c) => ["workspace", "unlock", c.ws("a")] },
        { args: (c) => ["workspace", "unlock", c.ws("b"), "--force"] },
        { env: TURN("t-2"), args: (c) => ["workspace", "unlock", c.ws("c")] },
        { args: (c) => ["workspace", "unlock", c.ws("c")] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "status lists live claims oldest first, with purposes",
      setup: (c) => {
        c.seedLock("a", { purpose: "middle" }, 20 * 60_000);
        c.seedLock("b", { persona: "jake" }, 40 * 60_000);
        c.seedLock("c", { purpose: "newest", conversation: "telegram:42" }, 5 * 60_000);
      },
      steps: [{ args: () => ["workspace", "status"] }],
    },
    {
      name: "corrupt and malformed records read as free and are pruned",
      setup: (c) => {
        c.write(c.lockDir, c.lockName("a"), "{not json");
        c.write(c.lockDir, c.lockName("b"), JSON.stringify({ workspace: 5, acquired_at: c.iso(0) }));
        c.write(c.lockDir, c.lockName("c"), JSON.stringify({ workspace: c.ws("c"), acquired_at: "yesterday" }));
        c.write(c.lockDir, "notes.txt", "left alone");
      },
      steps: [
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: () => ["workspace", "status"] },
        { args: (c) => ["workspace", "lock", c.ws("a")] },
      ],
    },
    {
      name: "a guard ticket held by a live process means contended",
      setup: (c) => c.seedTicket("a", "live"),
      steps: [
        { args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "unlock", c.ws("a")] },
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: (c) => ["workspace", "lock", c.ws("b")] },
      ],
    },
    {
      name: "a dead holder's ticket is ignored and removed",
      setup: (c) => c.seedTicket("a", "dead"),
      steps: [{ args: (c) => ["workspace", "lock", c.ws("a")] }],
    },
    {
      name: "an ownerless ticket blocks for a minute, then is removed",
      setup: (c) => {
        c.seedTicket("a", "none");
        c.seedTicket("b", "none-old");
      },
      steps: [
        { args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "lock", c.ws("b")] },
      ],
    },
    {
      name: "pruning a stale claim waits for the guard",
      setup: (c) => {
        c.seedLock("a", {}, 2 * 3600_000);
        c.seedTicket("a", "live");
      },
      steps: [
        { args: (c) => ["workspace", "status", c.ws("a")] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "an unwritable lock directory fails open, and says so",
      posixOnly: true,
      setup: (c) => {
        c.write(c.lockDir, ".keep", "");
        c.seedLock("b");
        chmodSync(c.lockDir, 0o555);
      },
      steps: [
        { args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: (c) => ["workspace", "unlock", c.ws("b")] },
        { args: (c) => ["workspace", "status", c.ws("b")] },
      ],
    },
    {
      name: "PHANTOMBOT_WORKSPACE_LOCKS=0 switches locking off",
      setup: (c) => c.seedLock("b"),
      steps: [
        { env: { PHANTOMBOT_WORKSPACE_LOCKS: " OFF " }, args: (c) => ["workspace", "lock", c.ws("a"), "--purpose", "x"] },
        { env: { PHANTOMBOT_WORKSPACE_LOCKS: "no" }, args: () => ["workspace", "status"] },
        { env: { PHANTOMBOT_WORKSPACE_LOCKS: "0" }, args: (c) => ["workspace", "unlock", c.ws("b")] },
        { env: { PHANTOMBOT_WORKSPACE_LOCKS: "false" }, args: (c) => ["workspace", "status", c.ws("b")] },
        { env: { PHANTOMBOT_WORKSPACE_LOCKS: "1" }, args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "PHANTOMBOT_WORKSPACE_LOCK_DIR moves the lock files",
      steps: [
        { env: { PHANTOMBOT_WORKSPACE_LOCK_DIR: "elsewhere" }, cwd: "ws", args: (c) => ["workspace", "lock", c.ws("a")] },
        { args: () => ["workspace", "status"] },
        { env: { PHANTOMBOT_WORKSPACE_LOCK_DIR: "elsewhere" }, cwd: "ws", args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "help prints the command tree and each subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["workspace", "--help"] },
        { env: PLAIN, args: () => ["workspace", "-h"] },
        { env: PLAIN, args: () => ["workspace", "lock", "--help"] },
        { env: PLAIN, args: () => ["workspace", "unlock", "--help"] },
        { env: PLAIN, args: () => ["workspace", "status", "--help"] },
        { env: PLAIN, args: () => ["workspace", "-h", "lock"] },
        { env: { FORCE_COLOR: "1" }, args: () => ["workspace", "status", "--help"], color: true },
      ],
    },
    {
      name: "usage errors exit 1 with the usage text and the error message",
      steps: [
        { env: PLAIN, args: () => ["workspace", "lock"] },
        { env: PLAIN, args: () => ["workspace", "unlock"] },
        { env: PLAIN, args: () => ["workspace", "bogus"] },
        { env: PLAIN, args: () => ["workspace"] },
        { env: { FORCE_COLOR: "1" }, args: () => ["workspace", "lock"], color: true },
      ],
    },
    {
      name: "colour and reporter follow consola's environment probes",
      steps: [
        // The provider probe is JS string truthiness: "false" still names GitHub Actions.
        // TERM=dumb keeps the plain expectation platform-neutral: on Windows consola/utils
        // colours whenever isWindows && !isDumbTerminal, and neither step is CI-coloured.
        // Goldens are compared after the runner strips ANSI (platform colour differs),
        // so each step's `color` assertion pins the raw colour decision on both engines;
        // cli.rs's color_decision test additionally covers the TTY branches.
        { env: { GITHUB_ACTIONS: "false", TERM: "dumb" }, args: () => ["workspace"], color: false },
        // CI alone switches to the Basic reporter but does not colour the output.
        { env: { CI: "1", TERM: "dumb" }, args: () => ["workspace"], color: false },
        // consola/utils colours on CI only for CI plus a classic provider var.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["workspace"], color: true },
        // NO_COLOR/FORCE_COLOR are key-presence probes, so an empty value counts.
        { env: { FORCE_COLOR: "" }, args: () => ["workspace"], color: true },
        { env: { CI: "1", GITHUB_ACTIONS: "1", NO_COLOR: "" }, args: () => ["workspace"], color: false },
        // FORCE_COLOR wins over a dumb terminal.
        { env: { FORCE_COLOR: "1", TERM: "dumb" }, args: () => ["workspace"], color: true },
      ],
    },
    {
      name: "parser corner cases: --, --no- overwrite, unknown flags",
      setup: (c) => {
        c.seedTurn("t-1", "running");
        c.seedLock("a", { turn_id: "t-1" });
      },
      steps: [
        { args: (c) => ["workspace", "status", "--", c.ws("a")] },
        { args: (c) => ["workspace", "lock", c.ws("b"), "--purpose", "a", "--no-purpose"] },
        { args: (c) => ["workspace", "lock", c.ws("c"), "--purpose", "a", "--bogus", "x"] },
        { args: (c) => ["workspace", "lock", c.ws("rel"), "--purpose=a", "--purpose=b"] },
        { args: (c) => ["workspace", "unlock", c.ws("a"), "--force", "--no-force"] },
        { args: (c) => ["workspace", "unlock", c.ws("a"), "--no-force", "--force"] },
        { args: () => ["workspace", "status"] },
      ],
    },
    {
      name: "a boolean flag's word value is number-coerced into a positional (JS String(number))",
      steps: [
        { args: () => ["workspace", "unlock", "--force", "1e21"] },
        { args: () => ["workspace", "unlock", "--force", "1e-7"] },
        { args: () => ["workspace", "unlock", "--force", "123456789012345678901"] },
        { args: () => ["workspace", "unlock", "--force", "007"] },
      ],
    },
  ],
};
