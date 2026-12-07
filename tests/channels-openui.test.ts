import { describe, expect, test } from "bun:test";
import {
  CardCapabilityTracker,
  hasOpenUiCap,
  encodeCardActionMarker,
  extractCardAction,
  hasOpenUiCard,
  renderCardActionMessage,
  stripOpenUiCards,
} from "../src/channels/openui.ts";
import { OPENUI_FENCE_MAX_CHARS, StreamSegmenter } from "../src/channels/streamSegmenter.ts";
import { PHANTOMCHAT_CARDS_INSTRUCTION } from "../src/channels/core/prompts.ts";

describe("openui capability tag", () => {
  test("reads caps from the rumor tags, any position after the name", () => {
    expect(hasOpenUiCap([["caps", "openui:1"]])).toBe(true);
    expect(hasOpenUiCap([["p", "x"], ["caps", "other:3", "openui:1"]])).toBe(true);
    expect(hasOpenUiCap([["caps", "openui:2"]])).toBe(false);
    expect(hasOpenUiCap([["v", "openui:1"]])).toBe(false);
    expect(hasOpenUiCap(undefined)).toBe(false);
  });
});

describe("card actions", () => {
  const msg = (o: unknown, readable = "▸ Promote") => `${readable}\n${encodeCardActionMarker(o as Record<string, unknown>)}`;
  test("a button press: marker removed, action read", () => {
    const r = extractCardAction(msg({ v: 1, kind: "button", action: "promote", label: "Promote" }));
    expect(r.text).toBe("▸ Promote");
    expect(r.action).toEqual({ kind: "button", action: "promote", label: "Promote" });
  });
  test("a form keeps only string/boolean values, bounded", () => {
    const values: Record<string, unknown> = { env: "dev", ok: true, n: 3, o: { x: 1 } };
    for (let i = 0; i < 50; i++) values[`f${i}`] = "v";
    const a = extractCardAction(msg({ v: 1, kind: "form", action: "f", values })).action!;
    expect(a.values!.env).toBe("dev");
    expect(a.values!.ok).toBe(true);
    expect("n" in a.values!).toBe(false);
    expect("o" in a.values!).toBe(false);
    expect(Object.keys(a.values!).length).toBe(32);
  });
  test("malformed, unknown-version and oversized payloads give no action, but the marker is still removed", () => {
    for (const bad of [
      "▸ x\n[openui-action:bm9wZQ==]", // "nope"
      msg({ v: 2, kind: "button", action: "x" }),
      msg({ v: 1, kind: "exec", action: "x" }),
      msg({ v: 1, kind: "button", action: "" }),
      msg({ v: 1, kind: "button", action: "x", label: "y".repeat(5000) }),
    ]) {
      const r = extractCardAction(bad);
      expect(r.action).toBeUndefined();
      expect(r.text).not.toContain("openui-action");
    }
  });
  test("only a LAST-line marker counts; text without one is untouched", () => {
    const mid = `[openui-action:${btoa('{"v":1,"kind":"button","action":"x"}')}]\nthen more text`;
    expect(extractCardAction(mid)).toEqual({ text: mid });
    expect(extractCardAction("plain")).toEqual({ text: "plain" });
  });
  test("the model message says it is the sender's input and nothing has run", () => {
    const m = renderCardActionMessage("▸ Promote", { kind: "button", action: "promote", label: "Promote" });
    expect(m.startsWith("▸ Promote")).toBe(true);
    expect(m).toContain('pressed the button with action "promote"');
    expect(m).toContain("exactly as if they had typed it");
  });
});

describe("stripOpenUiCards", () => {
  test("drops the card, keeps the summary and other code", () => {
    const t = "Summary here.\n\n```openui\nroot = Card(\"x\", [])\n```\n\nAfter.\n\n```ts\nconst a = 1\n```";
    const s = stripOpenUiCards(t);
    expect(s).toContain("Summary here.");
    expect(s).toContain("After.");
    expect(s).toContain("```ts\nconst a = 1\n```");
    expect(s).not.toContain("root = Card");
    expect(hasOpenUiCard(t)).toBe(true);
    expect(hasOpenUiCard(s)).toBe(false);
  });
  test("an unterminated card is removed to the end", () => {
    expect(stripOpenUiCards("Hi.\n```openui\nroot = Card(\"x\"")).toBe("Hi.");
  });
  test("a card at the very start, and tilde fences", () => {
    expect(stripOpenUiCards("~~~openui\nroot = Card(\"x\", [])\n~~~\nbye")).toBe("bye");
  });
  test("text without a card is returned untouched", () => {
    const t = "The word openui in prose.\n\n\n\nKeeps its spacing.";
    expect(stripOpenUiCards(t)).toBe(t);
  });
});

describe("CardCapabilityTracker", () => {
  test("every human must have said openui:1 in their LATEST message here", () => {
    const t = new CardCapabilityTracker();
    t.record("g", "A", true, 100);
    expect(t.allCan("g", ["a"])).toBe(true);
    expect(t.allCan("g", ["a", "b"])).toBe(false); // b never heard from
    t.record("g", "b", true, 50);
    expect(t.allCan("g", ["a", "b"])).toBe(true);
    t.record("g", "a", false, 200); // a switched to an old phone
    expect(t.allCan("g", ["a", "b"])).toBe(false);
    t.record("g", "a", true, 150); // a late backlog entry cannot reopen it
    expect(t.allCan("g", ["a", "b"])).toBe(false);
    expect(t.allCan("other", ["a"])).toBe(false); // per conversation
    expect(t.allCan("g", [])).toBe(false);
  });
});

describe("splitter keeps a card whole", () => {
  const big = (lang: string, n: number) =>
    "Summary.\n```" + lang + "\n" + Array.from({ length: n }, (_, i) => `r${i} = Text("row ${i} ${"x".repeat(40)}")`).join("\n") + "\n```\n";
  const run = (text: string) => {
    const s = new StreamSegmenter({ maxSentences: 3, maxChars: 500 });
    const out: string[] = [];
    for (const piece of text.match(/[\s\S]{1,37}/g)!) out.push(...s.push(piece).segments);
    out.push(...s.finish().segments);
    return out;
  };
  test("an 8 KB openui fence is one segment", () => {
    const segs = run(big("openui", 140));
    const card = segs.filter((s) => s.includes("```openui"));
    expect(card.length).toBe(1);
    expect(card[0]!.length).toBeGreaterThan(3500);
    expect(card[0]!.trimEnd().endsWith("```")).toBe(true);
  });
  test("an ordinary code fence of the same size is still split", () => {
    const segs = run(big("ts", 140));
    expect(segs.filter((s) => s.includes("```")).length).toBeGreaterThan(1);
  });
  test("a card past the card cap is force-split rather than unbounded", () => {
    const segs = run(big("openui", Math.ceil(OPENUI_FENCE_MAX_CHARS / 50) + 50));
    expect(segs.filter((s) => s.includes("```")).length).toBeGreaterThan(1);
    for (const s of segs) expect(s.length).toBeLessThan(OPENUI_FENCE_MAX_CHARS + 200);
  });
});

describe("cards prompt", () => {
  test("names every v1 component and the summary rule, and stays small", () => {
    for (const c of ["Card(", "Stack(", "Text(", "Stat(", "Badge(", "Table(", "Progress(", "BarChart(", "LineChart(",
      "PieChart(", "Link(", "Button(", "Form(", "Input(", "Select(", "Checkbox(", "DateInput("]) {
      expect(PHANTOMCHAT_CARDS_INSTRUCTION).toContain(c);
    }
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toContain("```openui");
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toMatch(/summary BEFORE it/);
    expect(PHANTOMCHAT_CARDS_INSTRUCTION.length).toBeLessThan(3000);
  });
  test("is card-first: structure gets a card, choices get buttons, prose is the summary", () => {
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toContain("CARD-FIRST");
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).not.toContain("Most replies stay plain text");
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toMatch(/choice you need back is Buttons/);
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toMatch(/1-2 sentence summary/);
    // Handoffs: an @name inside a card still wakes the phantom.
    expect(PHANTOMCHAT_CARDS_INSTRUCTION).toMatch(/hand off in the plain text,\s+never in the card/);
  });
});
