/**
 * PhantomChat activity bubble, phantombot's half of the contract.
 *
 * While a turn works, the app shows ONE quiet bubble that updates in place
 * ("⟳ Running a command", "◆ Decided: hold prod") and collapses to a one-line
 * summary ("4 steps · 1 decision · 12s") when the answer lands. It replaces
 * the pre-tool narration bubbles on apps that can draw it: those were ordinary
 * chat messages, persisted forever and paid for in model tokens on every turn.
 *
 * THE GATE. Same shape as cards (src/channels/openui.ts): the app adds
 * `activity:1` to the `["caps", …]` tag on the INNER rumor of every message it
 * sends. A turn uses the activity bubble only when it is a trusted TEXT reply
 * and every human reader's latest message carried the capability. Anyone else
 * keeps today's narration bubbles, so an older app never loses its progress.
 *
 * THE WIRE. A NIP-16 EPHEMERAL event (kind 20002): relays fan it out to who is
 * connected and never store it, exactly like the typing dots. Unlike the dots
 * its content says WHAT the phantom is doing, so it is NIP-44 encrypted to
 * each reader (one event per reader, `#p` = that reader, plus the
 * `["group", id]` tag in a group). Each event carries the WHOLE current state
 * (last MAX_LINES lines + counters), so a dropped event is healed by the next
 * one and order does not matter beyond `seq`.
 *
 * WHAT IT MAY SAY. Tool lines are built HERE, never from the tool's raw
 * arguments: a command line or a URL can hold a secret. A line is the short
 * description the model wrote for the call (redacted, clipped to 60), else a
 * fixed phrasebook line for a known command (`Checking a PR`), else the
 * kind plus the program name (`Running gh`) or a file's basename. Vault runs
 * never show the model's text or the secret names. Note
 * lines are text the model wrote before a tool, the same text that used to go
 * out as a narration bubble, clipped and passed through redactForLog.
 *
 * Full contract: docs/how-to/phantomchat-activity.md.
 */

import { redactForLog } from "../../lib/redact.ts";
import type { ToolCallDetail } from "../../harnesses/toolNote.ts";

/** The capability an app advertises to say it can draw the activity bubble. */
export const ACTIVITY_CAP = "activity:1";

/** NIP-16 ephemeral kind for activity updates. Must match the app. */
export const NOSTR_KIND_ACTIVITY = 20002;

/**
 * Re-send an UNCHANGED live state this often. The app drops a live bubble
 * after 45s without an update (LIVE_STALE_MS in phantomchat), so one long
 * tool call must still refresh it. Well under that TTL so a dropped event or
 * two is survivable.
 */
export const ACTIVITY_KEEPALIVE_MS = 15_000;

/**
 * Should the sender put the feed on the wire now? Always for the final `done`
 * event (if there is anything to show); otherwise when the state changed, or
 * when it is unchanged but the last send is ACTIVITY_KEEPALIVE_MS old.
 */
export function shouldFlushActivity(s: {
  done: boolean;
  empty: boolean;
  dirty: boolean;
  msSinceLastSend: number;
}): boolean {
  if (s.empty) return false;
  if (s.done || s.dirty) return true;
  return s.msSinceLastSend >= ACTIVITY_KEEPALIVE_MS;
}

/** Lines kept in the bubble (the newest). The counters still count all. */
export const MAX_LINES = 12;
/** Longest single line, in characters. */
export const MAX_LINE_CHARS = 140;

/** Does this rumor say the sending app can draw the activity bubble? */
export function hasActivityCap(tags: readonly (readonly string[])[] | undefined): boolean {
  if (!Array.isArray(tags)) return false;
  return tags.some(
    (t) => Array.isArray(t) && t[0] === "caps" && t.slice(1).includes(ACTIVITY_CAP),
  );
}

export type ActivityLineKind = "tool" | "note" | "decision";

export interface ActivityLine {
  k: ActivityLineKind;
  t: string;
  /** Repeat count for back-to-back identical tool lines (absent = 1). */
  n?: number;
}

/** One activity event's decrypted content. */
export interface ActivityPayload {
  v: 1;
  /** Turn id: the app replaces the bubble whose id matches. */
  id: string;
  /** Monotonic per turn; the app ignores an older seq than it has drawn. */
  seq: number;
  /** True on the last event of the turn: collapse to the summary. */
  done: boolean;
  lines: ActivityLine[];
  steps: number;
  decisions: number;
  /** Milliseconds since the turn started. */
  ms: number;
}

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

/**
 * The line for one tool call. In order of preference: the short description
 * the model wrote for the call (redacted and clipped), then the fixed
 * phrasebook line for a known command, then a line from the kind plus the
 * program name or a file basename. Never reads the title or
 * any argument: a command line or a URL can hold a secret.
 */
export function toolActivityLine(tool: ToolCallDetail): string {
  const vault = friendlyToolName(tool.name) === "vault";
  const described = vault ? "" : safeDescription(tool.description);
  if (described) return described;
  const file = tool.locations?.[0]?.path ? tidyName(basename(tool.locations[0].path)) : "";
  const program = tool.program ? tidyName(tool.program) : "";
  if (vault && tool.kind === "execute") {
    return program ? `Running ${program} with vault secrets` : "Running with vault secrets";
  }
  switch (tool.kind) {
    case "execute":
      // A phrasebook line is a fixed string from toolNote's table, never
      // command text, so it is shown as-is (tidied like any name).
      if (tool.phrase) return tidyName(tool.phrase) || `Running ${program}`;
      return program ? `Running ${program}` : "Running a command";
    case "read":
      return file ? `Reading ${file}` : "Reading a file";
    case "edit":
      return file ? `Editing ${file}` : "Editing a file";
    case "delete":
      return file ? `Deleting ${file}` : "Deleting a file";
    case "move":
      return file ? `Moving ${file}` : "Moving a file";
    case "search":
      return "Searching";
    case "fetch":
      return "Fetching from the web";
    default: {
      const name = friendlyToolName(tool.name);
      return name ? `Using ${name}` : "Using a tool";
    }
  }
}

const DECISION_RE = /^(?:◆\s*)?decided\s*[:\-–—]\s*/i;

/**
 * A turn's activity: lines, counters and a dirty flag the sender reads. Pure
 * state, no I/O, so it is tested without a transport.
 */
export class ActivityFeed {
  private readonly lines: ActivityLine[] = [];
  private steps = 0;
  private decisions = 0;
  private seq = 0;
  private dirty = false;
  private finished = false;

  constructor(
    readonly id: string,
    private readonly startedAt: number = Date.now(),
  ) {}

  /** A tool call started. */
  tool(detail: ToolCallDetail): void {
    if (this.finished) return;
    this.steps++;
    this.push("tool", toolActivityLine(detail));
  }

  /**
   * Text the model wrote before a tool. A line starting "Decided:" is a
   * decision; anything else is a note. Each paragraph becomes one clipped
   * line, so a stray essay cannot flood the bubble.
   */
  note(text: string): void {
    if (this.finished) return;
    for (const para of text.split(/\n{2,}/)) {
      const line = collapse(para);
      if (!line) continue;
      const safe = clip(collapse(redactForLog(line)), MAX_LINE_CHARS);
      if (DECISION_RE.test(safe)) {
        const body = safe.replace(DECISION_RE, "");
        if (!body) continue;
        this.decisions++;
        this.push("decision", body);
      } else {
        this.push("note", safe);
      }
    }
  }

  /** Nothing happened worth an event since the last snapshot? */
  get isDirty(): boolean {
    return this.dirty;
  }

  /** Did anything happen at all? (A turn with no tool needs no bubble.) */
  get isEmpty(): boolean {
    return this.lines.length === 0;
  }

  /** The state to send now; clears the dirty flag. `done` ends the turn. */
  snapshot(done = false, now = Date.now()): ActivityPayload {
    if (done) this.finished = true;
    this.dirty = false;
    this.seq++;
    return {
      v: 1,
      id: this.id,
      seq: this.seq,
      done,
      lines: this.lines.map((l) => ({ ...l })),
      steps: this.steps,
      decisions: this.decisions,
      ms: Math.max(0, now - this.startedAt),
    };
  }

  private push(k: ActivityLineKind, t: string): void {
    const last = this.lines.at(-1);
    if (k === "tool" && last && last.k === "tool" && last.t === t) {
      last.n = (last.n ?? 1) + 1;
    } else {
      this.lines.push({ k, t });
      if (this.lines.length > MAX_LINES) this.lines.splice(0, this.lines.length - MAX_LINES);
    }
    this.dirty = true;
  }
}

/**
 * What the model is told on a turn that uses the activity bubble, IN PLACE OF
 * the pre-tool narration instruction. Short on purpose: it is paid for on
 * every turn.
 */
export const ACTIVITY_INSTRUCTION = `# Activity bubble

The app shows your tool steps live in a small activity bubble, so do NOT
narrate before tool calls ("Checking…", "Let me look…"). Go straight to
the tool.

When you make a decision mid-task that changes the plan, you MAY write one
line, under 12 words, starting with "Decided:" right before your next tool
call (e.g. "Decided: hold prod, dev pipeline is red."). It goes to the
bubble, not the chat. Most turns need none.`;
