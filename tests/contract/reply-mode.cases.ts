/**
 * Contract cases for `phantombot reply-mode <mode>` (src/cli/replyMode.ts,
 * R7). Expectations: reply-mode.expected.json, recorded from the TypeScript
 * engine.
 *
 * What is observable is the output, the exit code, and the override file the
 * command leaves in the state directory (`reply-mode-overrides.json`: a JSON
 * map keyed by `<persona>\0<conversation>`, each entry `{ mode, touchedAt }`,
 * written with `JSON.stringify(state, null, 2)` plus a trailing newline).
 * `touchedAt` is normalised to `<TIME>`; the rest of the file is compared
 * byte for byte, so key order and formatting are part of the contract.
 *
 * The two error forms are the TypeScript CLI's own `throw new Error(...)`
 * lines: citty's `runMain` prints the error object (its stack names source
 * files, which differ per build, so frames are stripped) and then the message
 * again. Only the messages and the badge are part of the contract.
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import type { Ctx, Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

/** The two places a case can leave the override file. */
function stateSnapshot(c: Ctx): string[] {
  const files: Array<[string, string]> = [
    ["state/phantombot/reply-mode-overrides.json", join(c.stateDir, "phantombot", "reply-mode-overrides.json")],
    ["custom-state.json", join(c.home, "custom-state.json")],
  ];
  const out: string[] = [];
  for (const [name, path] of files) {
    if (!existsSync(path)) continue;
    const body = readFileSync(path, "utf8")
      .split(c.home)
      .join("<HOME>")
      .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g, "<TIME>");
    out.push(`${name} ${body}`);
  }
  return out;
}

const ENV = { PHANTOMBOT_PERSONA: "lena", PHANTOMBOT_CONVERSATION: "phantomchat:dm:seed" };

export const replyModeSuite: Suite = {
  area: "reply-mode",
  logPrefix: "replyMode:",
  files: (c) => ({ state: stateSnapshot(c) }),
  // citty's `runMain` prints a thrown Error with its stack; the frames name
  // source files, which differ per build. Strip SGR codes FIRST (compiled Bun
  // binaries colour their error banner), then the frames, then collapse the
  // blank lines the two consola calls leave behind.
  normText: (t) =>
    t
      .replace(/\x1b\[[0-9;]*m/g, "")
      .split("\n")
      .filter((l) => !/^\s+at /.test(l))
      .join("\n")
      .replace(/\n{3,}/g, "\n\n"),
  cases: [
    {
      name: "reply-mode --help and -h print the usage",
      steps: [
        { env: PLAIN, args: () => ["reply-mode", "--help"], color: false },
        { env: PLAIN, args: () => ["reply-mode", "-h"], color: false },
      ],
    },
    {
      name: "a missing mode prints the usage and the citty error",
      steps: [
        { env: PLAIN, args: () => ["reply-mode"], color: false },
        { env: PLAIN, args: () => ["reply-mode", "--persona", "p", "--conversation", "c"], color: false },
      ],
    },
    {
      name: "setting, overwriting and clearing one conversation's override",
      steps: [
        { args: () => ["reply-mode", "text", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "voice", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "default", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "clear", "--persona", "p", "--conversation", "c"] },
      ],
    },
    {
      name: "mode aliases and case normalise like normalizeReplyModeRequest",
      steps: [
        { args: () => ["reply-mode", "VOICE", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "auto", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "disable", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "disabled", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "Text", "--persona", "p", "--conversation", "c"] },
      ],
    },
    {
      name: "two conversations keep separate overrides",
      steps: [
        { args: () => ["reply-mode", "text", "--persona", "p", "--conversation", "c1"] },
        { args: () => ["reply-mode", "voice", "--persona", "p", "--conversation", "c2"] },
        { args: () => ["reply-mode", "default", "--persona", "p", "--conversation", "c1"] },
      ],
    },
    {
      name: "persona and conversation fall back to PHANTOMBOT_PERSONA and PHANTOMBOT_CONVERSATION",
      steps: [
        { env: ENV, args: () => ["reply-mode", "text"] },
        // Explicit flags win over the environment.
        { env: ENV, args: () => ["reply-mode", "voice", "--persona", "p", "--conversation", "c"] },
      ],
    },
    {
      name: "a missing persona or conversation is an error",
      steps: [
        { args: () => ["reply-mode", "text", "--persona", "p"] },
        { args: () => ["reply-mode", "text", "--conversation", "c"] },
        { args: () => ["reply-mode", "text"] },
        // An empty flag value is falsy in the TypeScript CLI: it falls back
        // to the env, which is unset here.
        { args: () => ["reply-mode", "text", "--persona", "", "--conversation", "c"] },
      ],
    },
    {
      name: "an invalid mode is an error",
      steps: [
        { args: () => ["reply-mode", "loud", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "text ", "--persona", "p", "--conversation", "c"] },
      ],
    },
    {
      name: "unknown flags are accepted and --flag=value forms parse",
      steps: [
        { args: () => ["reply-mode", "text", "--persona=p", "--conversation=c", "--bogus"] },
        { args: () => ["reply-mode", "--persona", "p", "--conversation", "c", "voice"] },
      ],
    },
    {
      name: "an empty PHANTOMBOT_PERSONA or PHANTOMBOT_CONVERSATION is falsy and errors",
      steps: [
        {
          env: { PHANTOMBOT_PERSONA: "", PHANTOMBOT_CONVERSATION: "phantomchat:dm:seed" },
          args: () => ["reply-mode", "text"],
        },
        {
          env: { PHANTOMBOT_PERSONA: "lena", PHANTOMBOT_CONVERSATION: "" },
          args: () => ["reply-mode", "text"],
        },
      ],
    },
    {
      name: "an override file holding a JSON array is kept as that array",
      setup: (c) => {
        mkdirSync(join(c.stateDir, "phantombot"), { recursive: true });
        writeFileSync(join(c.stateDir, "phantombot", "reply-mode-overrides.json"), "[\"x\"]");
      },
      steps: [
        { args: () => ["reply-mode", "text", "--persona", "p", "--conversation", "c"] },
        { args: () => ["reply-mode", "default", "--persona", "p", "--conversation", "c"] },
      ],
    },
    {
      name: "PHANTOMBOT_REPLY_MODE_STATE moves the override file",
      steps: [
        {
          env: { PHANTOMBOT_REPLY_MODE_STATE: "<HOME>/custom-state.json" },
          args: () => ["reply-mode", "text", "--persona", "p", "--conversation", "c"],
        },
        {
          env: { PHANTOMBOT_REPLY_MODE_STATE: "<HOME>/custom-state.json" },
          args: () => ["reply-mode", "default", "--persona", "p", "--conversation", "c"],
        },
      ],
    },
  ],
};
