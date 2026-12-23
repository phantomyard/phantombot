/**
 * Contract cases for the MCP command tree — `phantombot mcp` and its
 * subcommands (src/cli/mcp.ts, R7). Expectations: mcp.expected.json, recorded
 * from the TypeScript engine.
 *
 * Only the citty tree (help output, the `--help`/`-h` resolution, usage
 * errors and the usage path's colour probe) is part of this suite: `mcp help`,
 * `mcp add`, `mcp list` and `mcp remove` are native on the Rust engine now
 * (their output is pinned by `mcp::tests`), while the hub-backed subcommands
 * (`describe`, `status`, `search`, `call`, `login`, `proxy`) still hand over
 * to the TypeScript engine until the live MCP transport host is ported, so a
 * bare subcommand hands over and is not a case here.
 *
 * `mcp add` is the flag-heavy one: positionals first (`id`, then `--persona`
 * as a flag), then the transport/auth flags, ending in `--dry-run`.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const mcpSuite: Suite = {
  area: "mcp",
  logPrefix: "mcp:",
  files: () => ({}),
  cases: [
    {
      name: "mcp command help prints the tree and every subcommand's usage",
      steps: [
        { env: PLAIN, args: () => ["mcp", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "-h"], color: false },
        { env: PLAIN, args: () => ["mcp", "add", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "list", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "describe", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "status", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "search", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "call", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "login", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "remove", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "proxy", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "help", "--help"], color: false },
      ],
    },
    {
      name: "help wins anywhere in an mcp subcommand's argv",
      steps: [
        // citty resolves the named subcommand first, then honours --help even
        // when an unknown flag or positional sits before it.
        { env: PLAIN, args: () => ["mcp", "add", "--bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "call", "extra", "--help"], color: false },
        { env: PLAIN, args: () => ["mcp", "bogus", "--help"], color: false },
      ],
    },
    {
      name: "mcp usage errors reject unknown commands and missing positionals",
      steps: [
        { env: PLAIN, args: () => ["mcp", "bogus"], color: false },
        { env: PLAIN, args: () => ["mcp", "add"], color: false },
        { env: PLAIN, args: () => ["mcp", "describe"], color: false },
        { env: PLAIN, args: () => ["mcp", "call", "github"], color: false },
        { env: PLAIN, args: () => ["mcp", "login"], color: false },
        { env: PLAIN, args: () => ["mcp", "remove"], color: false },
        // mcp with no subcommand at all.
        { env: PLAIN, args: () => ["mcp"], color: false },
      ],
    },
    {
      name: "mcp usage is coloured only when consola colours the output",
      steps: [
        { env: { FORCE_COLOR: "1" }, args: () => ["mcp", "add", "--help"], color: true },
        { env: { FORCE_COLOR: "1" }, args: () => ["mcp", "--help"], color: true },
        // CI alone is not a colour signal for a piped stdout.
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["mcp", "call", "--help"], color: true },
      ],
    },
  ],
};
