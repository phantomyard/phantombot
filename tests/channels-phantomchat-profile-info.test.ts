import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { generateSecretKey, getPublicKey, verifyEvent } from "nostr-tools/pure";
import {
  buildPhantombotProfileInfo,
  PRINCIPAL_TAG_DOMAIN,
  principalTag,
} from "../src/channels/phantomchat/profileInfo.ts";
import {
  type RelayPool,
  SimplePoolPhantomchatTransport,
} from "../src/channels/phantomchat/transport.ts";
import type { NTNostrEvent } from "../src/lib/nostrCrypto.ts";

const BOT = "a".repeat(64);
const PRINCIPAL = "b".repeat(64);

describe("phantombot profile block", () => {
  test("principalTag is sha256 over the pinned domain string, case-insensitive", () => {
    // The PhantomChat app hashes this exact string: changing it breaks the pill.
    expect(PRINCIPAL_TAG_DOMAIN).toBe("phantombot-principal-v1");
    const expected = createHash("sha256")
      .update(`phantombot-principal-v1:${BOT}:${PRINCIPAL}`)
      .digest("hex");
    expect(principalTag(BOT, PRINCIPAL)).toBe(expected);
    expect(principalTag(BOT.toUpperCase(), PRINCIPAL.toUpperCase())).toBe(expected);
    // Pinned vector, shared with phantomchat src/tests/phantomchat/phantom-update.test.ts.
    expect(principalTag(BOT, PRINCIPAL)).toBe(
      "e9ec79c428f250ea029f18bd4edb9c61e5a77912d6b63e3fbd2c583fd8ca7dc1",
    );
  });

  test("a tag is bound to its phantom: the same principal tags differently elsewhere", () => {
    expect(principalTag(BOT, PRINCIPAL)).not.toBe(principalTag("c".repeat(64), PRINCIPAL));
  });

  test("never publishes a principal pubkey in the clear", () => {
    const info = buildPhantombotProfileInfo({
      version: "1.1.541",
      channel: "stable",
      embedded: false,
      botHex: BOT,
      principalHex: [PRINCIPAL],
    });
    expect(info).toEqual({
      version: "1.1.541",
      channel: "stable",
      embedded: false,
      principals: [principalTag(BOT, PRINCIPAL)],
    });
    expect(JSON.stringify(info)).not.toContain(PRINCIPAL);
  });

  test("skips non-hex principals and collapses duplicates", () => {
    const info = buildPhantombotProfileInfo({
      version: "1.1.541",
      channel: "preview",
      embedded: false,
      botHex: BOT,
      principalHex: [PRINCIPAL, PRINCIPAL.toUpperCase(), "npub1notahex", ""],
    });
    expect(info.principals).toEqual([principalTag(BOT, PRINCIPAL)]);
  });

  test("the built-in engine publishes no principals", () => {
    const info = buildPhantombotProfileInfo({
      version: "1.1.541",
      channel: "stable",
      embedded: true,
      botHex: BOT,
      principalHex: [PRINCIPAL],
    });
    expect(info.embedded).toBe(true);
    expect(info.principals).toEqual([]);
  });

  test("publishProfile carries the block in the signed kind-0 content", async () => {
    const published: NTNostrEvent[] = [];
    const fakePool: RelayPool = {
      subscribeMany() {
        return { close() {} };
      },
      publish(_relays, event) {
        published.push(event);
        return [Promise.resolve("ok")];
      },
      close() {},
    };
    const sk = generateSecretKey();
    const botHex = getPublicKey(sk);
    const transport = new SimplePoolPhantomchatTransport(sk, ["wss://relay.example"], fakePool);
    const phantombot = buildPhantombotProfileInfo({
      version: "1.1.541",
      channel: "stable",
      embedded: false,
      botHex,
      principalHex: [PRINCIPAL],
    });
    await transport.publishProfile({ name: "Lena", bot: true, phantombot });
    const ev = published[0]!;
    expect(verifyEvent(ev as Parameters<typeof verifyEvent>[0])).toBe(true);
    const meta = JSON.parse(ev.content);
    expect(meta.phantombot).toEqual(phantombot);
    expect(meta.phantombot.principals[0]).toBe(principalTag(botHex, PRINCIPAL));
  });

  test("a profile published without the block has no phantombot key", async () => {
    const published: NTNostrEvent[] = [];
    const fakePool: RelayPool = {
      subscribeMany() {
        return { close() {} };
      },
      publish(_relays, event) {
        published.push(event);
        return [Promise.resolve("ok")];
      },
      close() {},
    };
    const transport = new SimplePoolPhantomchatTransport(
      generateSecretKey(),
      ["wss://relay.example"],
      fakePool,
    );
    await transport.publishProfile({ name: "Lena", bot: true });
    expect("phantombot" in JSON.parse(published[0]!.content)).toBe(false);
  });
});
