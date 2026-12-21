/**
 * Contract cases for root `phantombot --help` / `-h` (src/cli/help.ts, R7).
 * Expectations: root-help.expected.json, recorded from the TypeScript engine.
 *
 * The root surface is the grouped command list, written straight to stdout
 * (not through consola), so it is plain in every environment and carries no
 * reporter prefix. Piped stdout has no width, so the renderer uses 80
 * columns; the 60 and 100 column layouts are pinned against TypeScript
 * fixtures in app/engine/src/root_help.rs.
 *
 * citty's resolution is the contract for which invocation lands on the root
 * surface: `--help` or `-h` with no known command named anywhere in argv,
 * including an unknown positional (`phantombot bogus --help`). A named
 * command (`--help workspace`, `workspace --help`) shows that command's own
 * usage and belongs to its own suite.
 *
 * The root invocation as a whole (no arguments, unknown command without
 * `--help`, `--version`) is routed at R9, not here.
 *
 * A bare `--help`/`-h` reaches the engine directly only from `ts` and the bare
 * Rust engine: the packaged app's front door prints its own `phantomyard-ai`
 * header first (app/src-tauri/src/front.rs, asserted by the S1 front-door
 * step in ci.yml), so the bare-help cases are `engineOnly` and the runner
 * skips them when an impl is `phantomyard-ai`.
 */

import type { Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const rootHelpSuite: Suite = {
  area: "root-help",
  logPrefix: "rootHelp:",
  files: () => ({}),
  cases: [
    {
      name: "root --help and -h print the grouped command surface",
      engineOnly: true,
      steps: [
        { env: PLAIN, args: () => ["--help"], color: false },
        { env: PLAIN, args: () => ["-h"], color: false },
      ],
    },
    {
      name: "root help stays plain under colour environments",
      engineOnly: true,
      steps: [
        // The renderer writes its string directly, so neither FORCE_COLOR nor
        // CI colourises it (the subcommand usage path does).
        { env: { FORCE_COLOR: "1" }, args: () => ["--help"], color: false },
        { env: { CI: "1", GITHUB_ACTIONS: "1" }, args: () => ["--help"], color: false },
      ],
    },
    {
      name: "an unknown positional with --help still shows the root surface",
      steps: [
        { env: PLAIN, args: () => ["bogus", "--help"], color: false },
        { env: PLAIN, args: () => ["--foo", "--help"], color: false },
      ],
    },
  ],
};
