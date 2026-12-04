import { describe, expect, test } from "bun:test";

import { DEFAULT_TELEGRAM_STREAMING } from "../src/config.ts";
import {
  createNarrationController,
  resolveOutgoingSuffix,
  resolveSpokenReply,
  segmenterOptionsFor,
  splitSpokenHandoff,
  VOICE_NOTE_MAX_CHARS,
  voiceNoteSegments,
} from "../src/channels/core/streaming.ts";

const streamingWith = (narrationFlushMs: number) => ({
  ...DEFAULT_TELEGRAM_STREAMING,
  narrationFlushMs,
});

describe("segmenterOptionsFor", () => {
  test("maps bubble sizing from the streaming config", () => {
    expect(
      segmenterOptionsFor({
        ...DEFAULT_TELEGRAM_STREAMING,
        bubbleMaxSentences: 3,
        bubbleMaxChars: 512,
      }),
    ).toEqual({ maxSentences: 3, maxChars: 512 });
  });
});

describe("resolveOutgoingSuffix", () => {
  test("returns only the un-sent suffix when the consumed prefix matches", () => {
    const streamed = "Hello there. ";
    const full = "Hello there. And the rest.";
    expect(resolveOutgoingSuffix(full, streamed, streamed.length)).toBe(
      "And the rest.",
    );
  });

  test("returns the full reply when nothing was consumed", () => {
    const full = "Hello there. And the rest.";
    expect(resolveOutgoingSuffix(full, "Hello there. ", 0)).toBe(full);
  });

  test("returns the full reply when the harness reformatted the prefix", () => {
    // The done.finalText diverges from what streamed live (reformatted), so the
    // consumed prefix no longer matches — we resend the whole thing rather than
    // silently truncate.
    const streamed = "hello there";
    const full = "Hello there — reformatted.";
    expect(resolveOutgoingSuffix(full, streamed, streamed.length)).toBe(full);
  });

  test("empty full reply yields empty output", () => {
    expect(resolveOutgoingSuffix("", "", 0)).toBe("");
  });
});

describe("createNarrationController", () => {
  test("flush emits the buffered narration as a single bubble", async () => {
    const sent: string[] = [];
    const narration = createNarrationController({
      streaming: streamingWith(0),
      enabled: true,
      send: async (t) => void sent.push(t),
    });
    narration.append("checking ");
    narration.append("your calendar…");
    await narration.flush();
    expect(sent).toEqual(["checking your calendar…"]);
  });

  test("buffer is cleared after a flush", async () => {
    const sent: string[] = [];
    const narration = createNarrationController({
      streaming: streamingWith(0),
      enabled: true,
      send: async (t) => void sent.push(t),
    });
    narration.append("first");
    await narration.flush();
    await narration.flush(); // nothing new buffered
    expect(sent).toEqual(["first"]);
  });

  test("empty / whitespace-only buffer never sends", async () => {
    const sent: string[] = [];
    const narration = createNarrationController({
      streaming: streamingWith(0),
      enabled: true,
      send: async (t) => void sent.push(t),
    });
    await narration.flush(true);
    narration.append("   \n  ");
    await narration.flush(true);
    expect(sent).toEqual([]);
  });

  test("disabled controller drops narration entirely", async () => {
    const sent: string[] = [];
    const narration = createNarrationController({
      streaming: streamingWith(0),
      enabled: false,
      send: async (t) => void sent.push(t),
    });
    narration.append("should never appear");
    await narration.flush(true);
    expect(sent).toEqual([]);
  });

  test("suppress() gates the flush even when enabled", async () => {
    const sent: string[] = [];
    let suppressed = true;
    const narration = createNarrationController({
      streaming: streamingWith(0),
      enabled: true,
      send: async (t) => void sent.push(t),
      suppress: () => suppressed,
    });
    narration.append("hidden while suppressed");
    await narration.flush(true);
    expect(sent).toEqual([]);
    // suppress is evaluated live on each flush — lift it and the buffered
    // narration surfaces on the next flush.
    suppressed = false;
    await narration.flush(true);
    expect(sent).toEqual(["hidden while suppressed"]);
  });

  test("throttles to at most one bubble per narrationFlushMs", async () => {
    const sent: string[] = [];
    // Large window: the initial flush clock is set at construction, so an
    // immediate non-forced flush is inside the window and stays quiet.
    const narration = createNarrationController({
      streaming: streamingWith(60_000),
      enabled: true,
      send: async (t) => void sent.push(t),
    });
    narration.append("too soon");
    await narration.flush();
    expect(sent).toEqual([]);
    // force bypasses the throttle window.
    await narration.flush(true);
    expect(sent).toEqual(["too soon"]);
  });
});

describe("resolveSpokenReply (voice-out speaks the answer, not the narration)", () => {
  test("no tool ran: speaks the whole reply", () => {
    expect(resolveSpokenReply("It is nine.", "It is nine.", [])).toBe(
      "It is nine.",
    );
  });

  test("narration before tools is dropped; only the text after the last tool is spoken", () => {
    const streamed =
      "Checking the logs. " + "Now the config. " + "It was the proxy.";
    const b1 = "Checking the logs. ".length;
    const b2 = b1 + "Now the config. ".length;
    expect(resolveSpokenReply(streamed, streamed, [b1, b2])).toBe(
      "It was the proxy.",
    );
  });

  test("answer written BEFORE a trailing tool (e.g. a memory capture) is still spoken", () => {
    const streamed = "Checking. " + "It was the proxy.";
    const b1 = "Checking. ".length;
    const b2 = streamed.length;
    expect(resolveSpokenReply(streamed, streamed, [b1, b2])).toBe(
      "It was the proxy.",
    );
  });

  test("tools ran but the model only spoke at the very end: speaks that", () => {
    expect(resolveSpokenReply("Done.", "Done.", [0])).toBe("Done.");
  });

  test("harness reformatted the final text (prefix mismatch): speaks the whole reply", () => {
    const streamed = "Checking. It was the proxy.";
    expect(
      resolveSpokenReply("**It was the proxy.**", streamed, ["Checking. ".length]),
    ).toBe("**It was the proxy.**");
  });

  test("nothing but whitespace anywhere: falls back to the full reply", () => {
    expect(resolveSpokenReply("  ", "  ", [1, 2])).toBe("  ");
  });
});

describe("voiceNoteSegments (a voice reply is ONE note)", () => {
  test("a multi-sentence answer is one note, not a clip per few sentences", () => {
    const answer =
      "I opened the PR. Kai and Omar are reviewing. Once both approve I merge it. " +
      "Then I move the pods. Then I email Diego. Legacy is not affected.";
    expect(voiceNoteSegments(answer)).toEqual([answer]);
  });

  test("only a reply past the TTS request limit is split, each part under it", () => {
    const sentence = "This sentence is padding for a very long spoken answer. ";
    const answer = sentence.repeat(Math.ceil((VOICE_NOTE_MAX_CHARS * 2) / sentence.length));
    const parts = voiceNoteSegments(answer);
    expect(parts.length).toBeGreaterThan(1);
    for (const p of parts) expect(p.length).toBeLessThanOrEqual(VOICE_NOTE_MAX_CHARS);
  });

  test("text with no sentence boundary is still cut under the limit", () => {
    // One 4,608-char run (Kai's #831 repro) and one long space-separated
    // sentence: the sentence splitter returns each whole, over the TTS limit.
    for (const answer of ["a".repeat(4_608), "word ".repeat(1_000).trim()]) {
      const parts = voiceNoteSegments(answer);
      expect(parts.length).toBeGreaterThan(1);
      for (const p of parts) expect(p.length).toBeLessThanOrEqual(VOICE_NOTE_MAX_CHARS);
      expect(parts.join("").replace(/\s/g, "")).toBe(answer.replace(/\s/g, ""));
    }
  });

  test("empty speaks nothing", () => {
    expect(voiceNoteSegments("  ")).toEqual([]);
  });
});

describe("splitSpokenHandoff (mentions go out as text, not audio)", () => {
  const reply =
    "I opened PR #398. Once both approve, I'll merge it.\n\n" +
    "@Kai @Omar please review PR #398 at 0ccf066.\n\n" +
    "Please check:\n1. Legacy plans no diff.\n2. The tolerations.";

  test("the answer is spoken; the handoff from its first mention on is text", () => {
    expect(splitSpokenHandoff(reply, ["kai", "omar"])).toEqual({
      spoken: "I opened PR #398. Once both approve, I'll merge it.",
      handoff:
        "@Kai @Omar please review PR #398 at 0ccf066.\n\n" +
        "Please check:\n1. Legacy plans no diff.\n2. The tolerations.",
    });
  });

  test("no mention of anyone else: all spoken", () => {
    expect(splitSpokenHandoff(reply, ["max"])).toEqual({ spoken: reply, handoff: "" });
    expect(splitSpokenHandoff(reply, [])).toEqual({ spoken: reply, handoff: "" });
  });

  test("a mention mid-paragraph still wakes, so that paragraph is text", () => {
    const r = splitSpokenHandoff("Done.\n\nI asked @kai to look at it.", ["Kai"]);
    expect(r).toEqual({ spoken: "Done.", handoff: "I asked @kai to look at it." });
  });

  test("a reply that is only a handoff speaks nothing", () => {
    expect(splitSpokenHandoff("@Kai please review #1.", ["kai"])).toEqual({
      spoken: "",
      handoff: "@Kai please review #1.",
    });
  });

  test("an email address is not a mention", () => {
    const t = "I emailed diego@kai.example about it.";
    expect(splitSpokenHandoff(t, ["kai"])).toEqual({ spoken: t, handoff: "" });
  });

  test("a blank line inside a code fence does not split the paragraph", () => {
    const t = "Summary.\n\n```\nline one\n\n@Kai inside code\n```";
    expect(splitSpokenHandoff(t, ["kai"])).toEqual({
      spoken: "Summary.",
      handoff: "```\nline one\n\n@Kai inside code\n```",
    });
  });
});
