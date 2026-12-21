/**
 * What a live activity surface (the PhantomChat activity bubble, the TUI's
 * tool rows and activity line) may say about a tool call — and whether the
 * call is worth showing at all.
 *
 * Two rules live here so every surface agrees:
 *
 *   - WHAT a step may say: the short description the model wrote for the
 *     call (redacted, clipped), else the fixed phrasebook line for a known
 *     command, else the kind plus the program name or a file basename. Never
 *     the title or any argument: a command line or a URL can hold a secret.
 *
 *   - WHETHER it is shown: only a call with a USEFUL description (something
 *     naming what runs — not a bare kind or name: "Running a command",
 *     "Using a tool", "tool"), and only once it has been running for
 *     TOOL_STEP_MIN_MS, so a quick call never flashes past. `useful` is a
 *     property of the line, not of the call: the vault run's line never
 *     carries the model's description, so it is only useful when it names a
 *     program.
 *
 * The PhantomChat wire format and feed stay in
 * src/channels/phantomchat/activity.ts; docs/how-to/phantomchat-activity.md.
 */

import { redactForLog } from "./redact.ts";
import type { ToolCallDetail } from "../harnesses/toolNote.ts";

/**
 * How long a tool call must have been running before a surface shows it.
 * Short calls are noise; only the slow step explains the wait.
 */
export const TOOL_STEP_MIN_MS = 3000;

const clip = (s: string, n: number): string =>
  s.length > n ? s.slice(0, n - 1).trimEnd() + "…" : s;

const collapse = (s: string): string => s.replace(/\s+/g, " ").trim();

/** Keep a name readable and harmless: letters, digits and a little punctuation. */
const tidyName = (s: string): string =>
  clip(collapse(s.replace(/[_]+/g, " ").replace(/[^\p{L}\p{N} .:-]/gu, "")), 40);

/** "mcp__phantombot__pbot_memory" → "memory"; "mcp__github__create_pr" → "github create pr". */
export function friendlyToolName(raw: string | undefined): string | undefined {
  if (!raw) return undefined;
  const parts = raw.split("__").filter(Boolean);
  if (parts[0] === "mcp" && parts.length >= 3) {
    const server = parts[1]!;
    const tool = parts.slice(2).join(" ").replace(/^pbot_/, "");
    const name = server === "phantombot" ? tool : `${server} ${tool}`;
    return tidyName(name) || undefined;
  }
  return tidyName(raw.replace(/^pbot_/, "")) || undefined;
}

const basename = (p: string): string => p.split(/[\\/]/).filter(Boolean).at(-1) ?? "";

/** Longest model-written step description shown, in characters. */
export const MAX_DESCRIPTION_CHARS = 60;

/**
 * The model's own description of a call, made safe to show: redacted,
 * stripped of control and markup characters, clipped. Empty when nothing
 * readable is left.
 */
export function safeDescription(raw: string | undefined): string {
  if (!raw) return "";
  const text = collapse(
    redactForLog(raw)
      .replace(/[\p{Cc}\p{Cf}]/gu, " ")
      .replace(/[`<>*_~|\\]/g, ""),
  ).replace(/[.\s]+$/, "");
  return clip(text, MAX_DESCRIPTION_CHARS);
}

/** The line a step shows, and whether that line tells the reader anything. */
interface StepLine {
  line: string;
  useful: boolean;
}

function describeToolStep(tool: ToolCallDetail): StepLine {
  const vault = friendlyToolName(tool.name) === "vault";
  const described = vault ? "" : safeDescription(tool.description);
  if (described) return { line: described, useful: true };
  const file = tool.locations?.[0]?.path ? tidyName(basename(tool.locations[0].path)) : "";
  const program = tool.program ? tidyName(tool.program) : "";
  if (vault && tool.kind === "execute") {
    return program
      ? { line: `Running ${program} with vault secrets`, useful: true }
      : { line: "Running with vault secrets", useful: false };
  }
  switch (tool.kind) {
    case "execute": {
      // A phrasebook line is a fixed string from toolNote's table, never
      // command text, so it is shown as-is (tidied like any name).
      const phrase = tool.phrase ? tidyName(tool.phrase) : "";
      if (phrase) return { line: phrase, useful: true };
      return program
        ? { line: `Running ${program}`, useful: true }
        : { line: "Running a command", useful: false };
    }
    case "read":
      return file
        ? { line: `Reading ${file}`, useful: true }
        : { line: "Reading a file", useful: false };
    case "edit":
      return file
        ? { line: `Editing ${file}`, useful: true }
        : { line: "Editing a file", useful: false };
    case "delete":
      return file
        ? { line: `Deleting ${file}`, useful: true }
        : { line: "Deleting a file", useful: false };
    case "move":
      return file
        ? { line: `Moving ${file}`, useful: true }
        : { line: "Moving a file", useful: false };
    case "search":
      return { line: "Searching", useful: false };
    case "fetch":
      return { line: "Fetching from the web", useful: false };
    default: {
      const name = friendlyToolName(tool.name);
      return name
        ? { line: `Using ${name}`, useful: true }
        : { line: "Using a tool", useful: false };
    }
  }
}

/** The line for one tool call, generic fallbacks included. */
export function toolActivityLine(tool: ToolCallDetail): string {
  return describeToolStep(tool).line;
}

/**
 * The line to SHOW for one tool call, or undefined when the call has no
 * useful description (only its kind or name). A surface drops the call
 * rather than print "Running a command".
 */
export function usefulToolActivityLine(tool: ToolCallDetail): string | undefined {
  const d = describeToolStep(tool);
  return d.useful ? d.line : undefined;
}

export { clip, collapse };
