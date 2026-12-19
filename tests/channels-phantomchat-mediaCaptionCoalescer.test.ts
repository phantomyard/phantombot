/**
 * Tests for the media → caption coalescer (receive side).
 *
 * The defect: a client that publishes an attachment and the typed text as TWO
 * events makes the phantom answer the attachment before it has read the
 * question. These tests pin the coalescing rules — one turn when the text
 * arrives in the window, unchanged behaviour when it does not.
 */

import { describe, expect, test } from "bun:test";

import type { ChannelMessage } from "../src/channels/core/types.ts";
import {
  DEFAULT_MEDIA_CAPTION_WINDOW_MS,
  isBareAttachment,
  MediaCaptionCoalescer,
} from "../src/channels/phantomchat/mediaCaptionCoalescer.ts";

const SENDER = "a".repeat(64);
const OTHER_SENDER = "b".repeat(64);
const DM = "dm-conversation";

function msg(over: Partial<ChannelMessage> = {}): ChannelMessage {
  return {
    conversationId: DM,
    senderId: SENDER,
    text: "",
    ...over,
  };
}

function attachment(over: Partial<ChannelMessage> = {}): ChannelMessage {
  return msg({
    media: {
      kind: "image",
      url: "https://blossom.example/abc",
      sha256: "abc123",
      keyHex: "00".repeat(32),
      ivHex: "11".repeat(12),
      mimeType: "image/png",
    },
    ...over,
  });
}

function text(body: string, over: Partial<ChannelMessage> = {}): ChannelMessage {
  return msg({ text: body, ...over });
}

/** A coalescer wired to a plain array, with a short window for the tests. */
function makeCoalescer(windowMs = 30) {
  const out: ChannelMessage[] = [];
  const coalescer = new MediaCaptionCoalescer({
    windowMs,
    dispatch: (m) => out.push(m),
  });
  return { coalescer, out };
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** A coalescer whose caption predicate is deliberately permissive (no media or
 * text clause of its own) — to prove the class does not depend on it. */
function makeCoalescerWith(predicate: (m: ChannelMessage) => boolean, windowMs = 30) {
  const out: ChannelMessage[] = [];
  const coalescer = new MediaCaptionCoalescer({
    windowMs,
    dispatch: (m) => out.push(m),
    canCarryCaption: predicate,
  });
  return { coalescer, out };
}

describe("isBareAttachment", () => {
  test("an attachment with no text is bare", () => {
    expect(isBareAttachment(attachment())).toBe(true);
  });

  test("an attachment with a caption is not bare", () => {
    expect(isBareAttachment(attachment({ text: "look at this" }))).toBe(false);
  });

  test("a voice note is never bare (its transcript IS the message)", () => {
    const voice = msg({
      media: {
        kind: "voice",
        url: "https://blossom.example/v",
        sha256: "v",
        keyHex: "00".repeat(32),
        ivHex: "11".repeat(12),
        mimeType: "audio/ogg",
      },
    });
    expect(isBareAttachment(voice)).toBe(false);
  });

  test("a reaction is not an attachment", () => {
    const reaction = msg({
      reaction: { conversationId: DM, targetMessageId: "m1", emoji: "👍", senderId: SENDER, groupId: undefined } as never,
      media: attachment().media,
    });
    expect(isBareAttachment(reaction)).toBe(false);
  });

  test("plain text is not an attachment", () => {
    expect(isBareAttachment(text("hello"))).toBe(false);
  });
});

describe("media caption coalescing", () => {
  test("text inside the window merges into ONE message carrying both", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment());
    expect(out).toHaveLength(0); // held, not dispatched
    expect(coalescer.heldConversations).toBe(1);

    coalescer.accept(text("what is this?"));

    expect(out).toHaveLength(1);
    expect(out[0]!.text).toBe("what is this?");
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(coalescer.heldConversations).toBe(0);
  });

  test("no text in the window dispatches the attachment alone", async () => {
    const { coalescer, out } = makeCoalescer(20);
    coalescer.accept(attachment());
    expect(out).toHaveLength(0);

    await sleep(60);

    expect(out).toHaveLength(1);
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(out[0]!.text).toBe("");
    expect(coalescer.heldConversations).toBe(0);
  });

  test("text from a DIFFERENT sender does not merge — the attachment is flushed first", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment());
    coalescer.accept(text("unrelated", { senderId: OTHER_SENDER }));

    expect(out).toHaveLength(2);
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(out[0]!.text).toBe("");
    expect(out[1]!.text).toBe("unrelated");
    expect(out[1]!.media).toBeUndefined();
  });

  test("a voice note is dispatched immediately and does not wait", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(
      msg({
        media: {
          kind: "voice",
          url: "https://blossom.example/v",
          sha256: "v",
          keyHex: "00".repeat(32),
          ivHex: "11".repeat(12),
          mimeType: "audio/ogg",
        },
      }),
    );
    expect(out).toHaveLength(1);
    expect(coalescer.heldConversations).toBe(0);
  });

  test("an attachment that already carries a caption is not held", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment({ text: "already captioned" }));
    expect(out).toHaveLength(1);
    expect(out[0]!.text).toBe("already captioned");
  });

  test("a burst: the first file takes the caption, the rest keep their own turns", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "first" } }));
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "second" } }));
    expect(out).toHaveLength(0);

    coalescer.accept(text("compare these"));

    expect(out).toHaveLength(2);
    expect(out[0]!.text).toBe("compare these");
    expect(out[0]!.media?.sha256).toBe("first");
    expect(out[1]!.text).toBe("");
    expect(out[1]!.media?.sha256).toBe("second");
  });

  test("a burst from a different sender flushes the first hold and starts a new one", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "mine" } }));
    coalescer.accept(
      attachment({
        senderId: OTHER_SENDER,
        media: { ...attachment().media!, sha256: "theirs" },
      }),
    );
    expect(out).toHaveLength(1);
    expect(out[0]!.media?.sha256).toBe("mine");
    expect(coalescer.heldConversations).toBe(1);

    coalescer.accept(text("mine, really"));
    expect(coalescer.heldConversations).toBe(0);
    // The text belongs to SENDER, so it does not absorb OTHER_SENDER's file.
    expect(out).toHaveLength(3);
    expect(out[1]!.media?.sha256).toBe("theirs");
    expect(out[2]!.text).toBe("mine, really");
  });

  test("two conversations never merge into each other", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment({ conversationId: "group:1" }));
    coalescer.accept(text("dm question", { conversationId: DM }));

    expect(out).toHaveLength(1);
    expect(out[0]!.text).toBe("dm question");
    expect(out[0]!.media).toBeUndefined();
    expect(coalescer.heldConversations).toBe(1); // the group file still waits
  });

  test("flushAll dispatches whatever is still held", () => {
    const { coalescer, out } = makeCoalescer(10_000);
    coalescer.accept(attachment());
    coalescer.accept(attachment({ conversationId: "group:1" }));
    expect(out).toHaveLength(0);

    coalescer.flushAll();

    expect(out).toHaveLength(2);
    expect(coalescer.heldConversations).toBe(0);
  });

  test("flushAll is a no-op on an empty coalescer", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.flushAll();
    expect(out).toHaveLength(0);
  });

  test("a reaction passes straight through and does not end a hold", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(attachment());
    coalescer.accept(
      msg({
        reaction: {
          conversationId: DM,
          targetMessageId: "m1",
          emoji: "👍",
          senderId: SENDER,
          groupId: undefined,
        } as never,
      }),
    );

    expect(out).toHaveLength(1);
    expect(out[0]!.reaction).toBeDefined();
    expect(coalescer.heldConversations).toBe(1);
  });

  test("canCarryCaption=false flushes the attachment and passes the text through", () => {
    const out: ChannelMessage[] = [];
    const coalescer = new MediaCaptionCoalescer({
      windowMs: 30,
      dispatch: (m) => out.push(m),
      canCarryCaption: (m) => !m.text.trim().startsWith("/"),
    });

    coalescer.accept(attachment());
    coalescer.accept(text("/stop"));

    expect(out).toHaveLength(2);
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(out[0]!.text).toBe("");
    expect(out[1]!.text).toBe("/stop");
  });

  test("plain text with nothing held is dispatched immediately", () => {
    const { coalescer, out } = makeCoalescer();
    coalescer.accept(text("just talking"));
    expect(out).toHaveLength(1);
  });

  test("the default window is the documented 2s", () => {
    expect(DEFAULT_MEDIA_CAPTION_WINDOW_MS).toBe(2_000);
  });

  /**
   * A message that brings its OWN attachment must never capture a held one.
   * The merge dispatches `{...msg, media: first.media}`, so absorbing a second
   * file would drop it silently — and a photo followed by a voice note inside
   * the 2s window is ordinary usage. The guard lives in the class itself, so a
   * caller whose predicate forgets the clause cannot cause the loss.
   */
  test("a permissive canCarryCaption still never lets a message absorb an attachment", () => {
    const { coalescer, out } = makeCoalescerWith(() => true);
    coalescer.accept(attachment({ messageId: "img-1" }));
    coalescer.accept(
      msg({
        messageId: "voice-1",
        media: {
          kind: "voice",
          url: "https://blossom.example/v",
          sha256: "voice-bytes",
          keyHex: "00".repeat(32),
          ivHex: "11".repeat(12),
          mimeType: "audio/ogg",
        },
      }),
    );

    expect(out).toHaveLength(2);
    // The held image first, exactly as before the PR…
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(out[0]!.text).toBe("");
    // …then the voice note, intact and with its transcript window untouched.
    expect(out[1]!.media?.kind).toBe("voice");
    expect(out[1]!.media?.sha256).toBe("voice-bytes");
    expect(out[1]!.messageId).toBe("voice-1");
  });

  test("a second attachment with its own caption keeps its own media", () => {
    const { coalescer, out } = makeCoalescerWith(() => true);
    coalescer.accept(attachment({ messageId: "img-1" }));
    coalescer.accept(
      attachment({
        messageId: "img-2",
        text: "see this",
        media: { ...attachment().media!, sha256: "second-bytes" },
      }),
    );

    expect(out).toHaveLength(2);
    expect(out[0]!.media?.sha256).toBe("abc123");
    expect(out[1]!.text).toBe("see this");
    expect(out[1]!.media?.sha256).toBe("second-bytes");
  });

  test("a merge reports the absorbed attachment's id so it can still be receipted", () => {
    const dispatched: { msg: ChannelMessage; also?: string[] }[] = [];
    const coalescer = new MediaCaptionCoalescer({
      windowMs: 30,
      dispatch: (m, also) => dispatched.push({ msg: m, also }),
    });

    coalescer.accept(attachment({ messageId: "img-1" }));
    coalescer.accept(text("what is this?", { messageId: "txt-1" }));

    expect(dispatched).toHaveLength(1);
    expect(dispatched[0]!.msg.messageId).toBe("txt-1");
    expect(dispatched[0]!.also).toEqual(["img-1"]);
  });

  test("a merge carries the absorbed attachment's RUMOR id for delete for everyone", () => {
    // The app deletes by rumor id; the merged message keeps the caption's, so
    // the attachment's would otherwise be lost (#841 review).
    const dispatched: { msg: ChannelMessage; also?: string[] }[] = [];
    const coalescer = new MediaCaptionCoalescer({
      windowMs: 30,
      dispatch: (m, also) => dispatched.push({ msg: m, also }),
    });

    coalescer.accept(attachment({ messageId: "img-app", rumorId: "img-rumor" }));
    coalescer.accept(text("what is this?", { messageId: "txt-app", rumorId: "txt-rumor" }));

    expect(dispatched).toHaveLength(1);
    expect(dispatched[0]!.msg.rumorId).toBe("txt-rumor");
    expect(dispatched[0]!.msg.absorbedRumorIds).toEqual(["img-rumor"]);
    // Receipts stay app ids only.
    expect(dispatched[0]!.also).toEqual(["img-app"]);
  });

  test("the window is measured from the FIRST attachment, not the last", async () => {
    const { coalescer, out } = makeCoalescer(40);
    coalescer.accept(attachment());
    await sleep(25);
    coalescer.accept(attachment());
    await sleep(40);
    // 65ms after the first arrival: both are out, the burst did not extend it.
    expect(out).toHaveLength(2);
    expect(coalescer.heldConversations).toBe(0);
  });
});

/**
 * ONE ARRIVAL INTERRUPTS ONCE (#736 review at d5ca656).
 *
 * `interrupt: false` exists because an interrupt FLUSHES the queue, so a
 * follower that interrupted would throw away the message its own arrival had
 * just delivered. The mark must therefore cover exactly the messages of the
 * SAME publish batch as the head — never a message that merely happened to
 * arrive while something was held. Over-applying it is the opposite failure:
 * a named "stop" that cannot abort the turn it was sent to stop.
 */
describe("one arrival interrupts once", () => {
  /** A coalescer that records the dispatch options, not just the messages. */
  function makeRecordingCoalescer(
    opts: {
      windowMs?: number;
      canCarryCaption?: (m: ChannelMessage) => boolean;
    } = {},
  ) {
    const out: {
      msg: ChannelMessage;
      interrupt: boolean | undefined;
      also: string[] | undefined;
    }[] = [];
    const coalescer = new MediaCaptionCoalescer({
      windowMs: opts.windowMs ?? 30,
      canCarryCaption: opts.canCarryCaption,
      dispatch: (m, also, dispatchOpts) =>
        out.push({
          msg: m,
          interrupt: dispatchOpts?.interrupt,
          also,
        }),
    });
    return { coalescer, out };
  }

  const interrupts = (entry: { interrupt: boolean | undefined }): boolean =>
    entry.interrupt !== false;

  test("the merged message interrupts; the burst's extra files do not", () => {
    const { coalescer, out } = makeRecordingCoalescer();
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "first" } }));
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "second" } }));
    coalescer.accept(text("what about these?"));

    expect(out).toHaveLength(2);
    const [merged, extra] = out as [(typeof out)[0], (typeof out)[0]];
    expect(merged.msg.text).toBe("what about these?");
    expect(merged.msg.media?.sha256).toBe("first");
    expect(extra.msg.media?.sha256).toBe("second");
    expect(interrupts(merged)).toBe(true);
    expect(extra.interrupt).toBe(false);
  });

  test("hold expiry: the burst head interrupts, its tail does not", async () => {
    const { coalescer, out } = makeRecordingCoalescer({ windowMs: 20 });
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "first" } }));
    coalescer.accept(attachment({ media: { ...attachment().media!, sha256: "second" } }));
    expect(out).toHaveLength(0);

    await sleep(60);

    expect(out).toHaveLength(2);
    expect(interrupts(out[0]!)).toBe(true);
    // Without this, expiry is the same loss vector the merge path just fixed:
    // the second file's interrupt would flush the first one out of the backlog.
    expect(out[1]!.interrupt).toBe(false);
  });

  test("a held burst from one sender, expired, does not demote a later message", async () => {
    const { coalescer, out } = makeRecordingCoalescer({ windowMs: 20 });
    coalescer.accept(attachment());
    await sleep(60);
    expect(out).toHaveLength(1);
    expect(interrupts(out[0]!)).toBe(true);
  });

  test("a message from a DIFFERENT sender ends the hold and keeps its interrupt rights", () => {
    const { coalescer, out } = makeRecordingCoalescer();
    // One person's file is held...
    coalescer.accept(attachment({ senderId: OTHER_SENDER }));
    // ...when somebody else sends a message that must abort a running turn.
    coalescer.accept(text("stop — do Z instead"));

    expect(out).toHaveLength(2);
    expect(out[0]!.msg.media?.sha256).toBe("abc123"); // the held file still goes out
    expect(out[1]!.msg.text).toBe("stop — do Z instead");
    // Two people are two arrivals. Suppressing this interrupt made the stop wait
    // behind the very turn it was meant to abort.
    expect(interrupts(out[1]!)).toBe(true);
  });

  test("a same-sender message that cannot take the caption queues behind the burst", () => {
    const { coalescer, out } = makeRecordingCoalescer();
    coalescer.accept(attachment());
    // A voice note: it brings media of its own, so the hold cannot merge into
    // it. Same sender, though, so it is still one arrival — and queuing is the
    // only safe choice: letting it interrupt would flush the attachment queued
    // a moment earlier and lose the file. ACCEPTED: this message waits for the
    // turn in front of it instead of aborting it.
    coalescer.accept(
      msg({
        text: "lena, drop that and look at this",
        media: {
          kind: "voice",
          url: "https://blossom.example/v",
          sha256: "v",
          keyHex: "00".repeat(32),
          ivHex: "11".repeat(12),
          mimeType: "audio/ogg",
        },
      }),
    );

    expect(out).toHaveLength(2);
    expect(out[0]!.msg.media?.sha256).toBe("abc123");
    expect(out[1]!.msg.text).toBe("lena, drop that and look at this");
    expect(out[1]!.interrupt).toBe(false);
  });

  test("a message the caller's predicate refuses queues when it is the same sender", () => {
    // The server narrows `canCarryCaption` to exclude control commands.
    const { coalescer, out } = makeRecordingCoalescer({
      canCarryCaption: (m) => !m.text.startsWith("/"),
    });
    coalescer.accept(attachment());
    coalescer.accept(text("/stop"));

    expect(out).toHaveLength(2);
    expect(out[1]!.msg.text).toBe("/stop");
    // Moot in practice — the server routes control commands to runSlash,
    // off-chain, so they never reach the interrupt path at all.
    expect(out[1]!.interrupt).toBe(false);
  });

});
