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
 * The root invocation that names no command is part of the same R7 surface:
 * `--version` alone prints the bare version (the entrypoint answers it
 * before citty), while a bare call without a terminal and an unknown
 * positional both print the root help on stdout and consola's error line on
 * stderr, exit 1 (citty's `runMain` shows the root usage for a `CLIError`).
 * With a terminal a bare call opens the TUI instead; that is not a case.
 *
 * A bare `--help`/`-h` reaches the engine directly only from `ts` and the bare
 * Rust engine: the packaged app's front door prints its own `phantomyard-ai`
 * header first (app/src-tauri/src/front.rs, asserted by the S1 front-door
 * step in ci.yml), so the bare-help cases are `engineOnly` and the runner
 * skips them when an impl is `phantomyard-ai`. The app's front door also
 * answers `--version` itself (probing the engine) and opens Desktop for a
 * bare call with no terminal, so those two cases are `engineOnly` as well.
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
    {
      name: "root --version prints the bare version",
      engineOnly: true,
      steps: [
        { env: PLAIN, args: () => ["--version"], color: false },
        // Written straight to stdout, so colour environments leave it alone.
        { env: { FORCE_COLOR: "1" }, args: () => ["--version"], color: false },
      ],
    },
    {
      name: "a bare root invocation with no terminal prints the root help and errors",
      engineOnly: true,
      steps: [
        { env: PLAIN, args: () => [], color: false },
        // `-v` is not the version probe: citty looks for a command and finds none.
        { env: PLAIN, args: () => ["-v"], color: false },
      ],
    },
    {
      name: "an unknown command prints the root help and names it",
      steps: [
        { env: PLAIN, args: () => ["bogus"], color: false },
        // The first positional anywhere in argv is the command citty looks
        // for: flags before it are parsed, a known command here would dispatch.
        { env: PLAIN, args: () => ["--foo", "bogus"], color: false },
        // Only an exact single `--version` is the version probe.
        { env: PLAIN, args: () => ["--version", "x"], color: false },
      ],
    },
    {
      name: "a flag before the command, and a launch flag beside an unknown one",
      steps: [
        // The flag is dropped and the command runs.
        { env: PLAIN, args: () => ["--foo", "p2p", "--help"], color: false },
        { env: PLAIN, args: () => ["--no-tui", "p2p", "--help"], color: false },
        // `--persona` takes no value at the root: `p` is the command.
        { env: PLAIN, args: () => ["--persona", "p", "p2p"], color: false },
        { env: PLAIN, args: () => ["bogus", "--persona", "p"], color: false },
      ],
    },
  ],
};