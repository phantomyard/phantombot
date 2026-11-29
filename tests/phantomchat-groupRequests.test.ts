/**
 * Phantom group requests, phantom side: the protocol module and
 * `phantombot group`. The principal's app is played by FakeApp over a fake
 * relay pool, with real NIP-17 gift-wraps both ways, speaking phantomchat's
 * docs/GROUP-REQUESTS.md.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { runGroup, type GroupNoticeSend } from "../src/cli/group.ts";
import type { Config } from "../src/config.ts";
import {
  buildRequest,
  cleanTitle,
  GROUP_REQUEST_TAG,
  GROUP_REQUEST_TYPE,
  isGroupRequestRumor,
  parseResult,
  TITLE_MAX,
} from "../src/channels/phantomchat/groupRequests.ts";
import { CONTROL_TAG } from "../src/channels/phantomchat/localTools.ts";
import { savePhantomchatPersonaConfig } from "../src/channels/phantomchat/personaStore.ts";
import { generateIdentity } from "../src/lib/nostrIdentity.ts";
import {
  createGiftWrap,
  createRumor,
  createSeal,
  type NTNostrEvent,
  unwrapNip17Message,
} from "../src/lib/nostrCrypto.ts";

type Id = ReturnType<typeof generateIdentity>;
type OnEvent = (e: NTNostrEvent) => void;

const RELAYS = ["wss://relay.test"];
const GID = "ab".repeat(48);
const KAI = "c".repeat(64);

function appWrap(from: Id, toHex: string, body: Record<string, unknown>): NTNostrEvent {
  const rumor = createRumor(JSON.stringify({ type: GROUP_REQUEST_TYPE, ...body }), from.secretKey, [
    ["p", toHex],
    [...GROUP_REQUEST_TAG],
    [...CONTROL_TAG],
  ]);
  return createGiftWrap(createSeal(rumor, from.secretKey, toHex), toHex) as unknown as NTNostrEvent;
}

/** The relay pool AND one principal's app, answering with `answer`. */
class FakeApp {
  subscribers: OnEvent[] = [];
  received: Array<{ tags: string[][]; body: Record<string, unknown> }> = [];
  closed = 0;
  answer: ((body: Record<string, unknown>) => Record<string, unknown> | undefined) | undefined;
  constructor(
    readonly identity: Id,
    readonly personaHex: () => string,
  ) {}
  subscribeMany(_r: string[], _f: unknown, params: { onevent?: OnEvent }) {
    if (params.onevent) this.subscribers.push(params.onevent);
    return { close: () => {} };
  }
  publish(_r: string[], event: NTNostrEvent) {
    const to = event.tags.find((t) => t[0] === "p")?.[1] ?? "";
    if (to === this.identity.publicKeyHex) queueMicrotask(() => this.#read(event));
    return [Promise.resolve("ok")];
  }
  close() {
    this.closed++;
  }
  #read(event: NTNostrEvent) {
    const rumor = unwrapNip17Message(event, this.identity.secretKey);
    const body = JSON.parse(rumor.content) as Record<string, unknown>;
    this.received.push({ tags: rumor.tags, body });
    const reply = this.answer?.(body);
    if (reply) {
      const wrap = appWrap(this.identity, this.personaHex(), { t: "result", requestId: body.requestId, ...reply });
      for (const s of this.subscribers) s(wrap);
    }
  }
}

function sink(): ((s: string) => void) & { text: string } {
  const fn = ((s: string) => {
    fn.text += s;
  }) as ((s: string) => void) & { text: string };
  fn.text = "";
  return fn;
}

let root: string;
let config: Config;
let persona: Id;
let owner: Id;
let app: FakeApp;
let notices: Array<{ groupId: string; members: string[]; text: string }>;
const sendNotice: GroupNoticeSend = async ({ groupId, members, text }) => {
  notices.push({ groupId, members, text });
};

const ENV = {
  PHANTOMBOT_PERSONA: "ana",
  PHANTOMBOT_CONVERSATION: `phantomchat:group:${GID}`,
  PHANTOMBOT_TURN_ID: "t1",
  PHANTOMBOT_TRUSTED: "1",
} as NodeJS.ProcessEnv;

beforeEach(async () => {
  root = mkdtempSync(join(tmpdir(), "pb-grouprequests-"));
  config = { personasDir: join(root, "personas"), defaultPersona: "ana" } as unknown as Config;
  mkdirSync(join(config.personasDir, "ana"), { recursive: true });
  persona = generateIdentity();
  owner = generateIdentity();
  await savePhantomchatPersonaConfig(join(config.personasDir, "ana"), {
    nsec: persona.nsec,
    relays: RELAYS,
    allowedNpubs: [owner.npub],
  });
  app = new FakeApp(owner, () => persona.publicKeyHex);
  notices = [];
});
afterEach(() => rmSync(root, { recursive: true, force: true }));

const base = () => ({ config, env: ENV, makePool: () => app, waitS: 0.5, sendNotice });

describe("protocol", () => {
  test("recognised on the tag alone", () => {
    expect(isGroupRequestRumor({ tags: [[...GROUP_REQUEST_TAG]] })).toBe(true);
    expect(isGroupRequestRumor({ tags: [["control", "true"]] })).toBe(false);
    expect(isGroupRequestRumor({ tags: undefined })).toBe(false);
  });

  test("buildRequest validates the action, group, member and title", () => {
    expect(buildRequest({ groupId: GID, action: "add_member", target: "@Kai" })).toMatchObject({
      t: "request", groupId: GID, action: "add_member", target: "Kai",
    });
    expect(() => buildRequest({ groupId: GID, action: "delete_group" })).toThrow();
    expect(() => buildRequest({ groupId: "not-a-group", action: "rename", name: "x" })).toThrow();
    expect(() => buildRequest({ groupId: GID, action: "remove_member" })).toThrow();
    expect(() => buildRequest({ groupId: GID, action: "rename", name: " \n " })).toThrow();
    expect(buildRequest({ groupId: GID, action: "rename", name: "a\nb" }).name).toBe("a b");
  });

  test("asked rides only on a rename, and only when set", () => {
    expect(buildRequest({ groupId: GID, action: "rename", name: "x", asked: true }).asked).toBe(true);
    expect("asked" in buildRequest({ groupId: GID, action: "rename", name: "x" })).toBe(false);
    expect("asked" in buildRequest({ groupId: GID, action: "rename", name: "x", asked: false })).toBe(false);
    expect(() => buildRequest({ groupId: GID, action: "add_member", target: "Kai", asked: true })).toThrow();
  });

  test("titles are one capped line with no control or bidi characters", () => {
    expect(cleanTitle("  Deye\u202e battery\u0000 review  ")).toBe("Deye battery review");
    expect(cleanTitle("x".repeat(300)).length).toBe(TITLE_MAX);
  });

  test("parseResult binds to the request id and validates fields", () => {
    const ok = (b: object) => JSON.stringify({ type: GROUP_REQUEST_TYPE, t: "result", requestId: "r1", ...b });
    expect(parseResult(ok({ status: "ok", message: "added", target: KAI, members: [KAI, "junk"] }), "r1")).toEqual({
      status: "ok", message: "added", target: KAI, members: [KAI],
    });
    expect(parseResult(ok({ status: "ok" }), "other")).toBeUndefined();
    expect(parseResult(ok({ status: "maybe" }), "r1")).toBeUndefined();
    expect(parseResult("nope", "r1")).toBeUndefined();
  });
});

describe("phantombot group", () => {
  test("add: asks the principal's app, announces the change in the group without an @", async () => {
    app.answer = () => ({ status: "ok", message: "added", target: KAI, members: [owner.publicKeyHex, persona.publicKeyHex, KAI] });
    const out = sink();
    const code = await runGroup({ ...base(), action: "add_member", member: "Kai", json: true, out, err: sink() });
    expect(code).toBe(0);
    expect(app.received).toHaveLength(1);
    const { body, tags } = app.received[0]!;
    expect(body).toMatchObject({ type: GROUP_REQUEST_TYPE, t: "request", groupId: GID, action: "add_member", target: "Kai" });
    expect(tags).toContainEqual([...GROUP_REQUEST_TAG]);
    expect(tags).toContainEqual([...CONTROL_TAG]);
    expect(tags.some((t) => t[0] === "group")).toBe(false);
    expect(JSON.parse(out.text)).toMatchObject({ status: "ok", announced: true });
    expect(notices).toEqual([{ groupId: GID, members: [owner.publicKeyHex, persona.publicKeyHex, KAI], text: expect.stringContaining("Added Kai") }]);
    expect(notices[0]!.text).not.toContain("@");
    expect(app.closed).toBeGreaterThan(0);
  });

  test("a refusal is reported, exit 1, and nothing is announced", async () => {
    app.answer = () => ({ status: "refused", message: "only Phantom contacts can be added or removed by a phantom, never a person" });
    const out = sink();
    const code = await runGroup({ ...base(), action: "add_member", member: "Corinne", out, err: sink() });
    expect(code).toBe(1);
    expect(out.text).toContain("refused: only Phantom contacts");
    expect(notices).toEqual([]);
  });

  test("a no-op ok (already a member) announces nothing", async () => {
    app.answer = () => ({ status: "ok", message: "already a member", target: KAI, members: [KAI] });
    expect(await runGroup({ ...base(), action: "add_member", member: "Kai", out: sink(), err: sink() })).toBe(0);
    expect(notices).toEqual([]);
  });

  test("rename sends the cleaned title", async () => {
    app.answer = (b) => ({ status: "ok", message: "renamed", name: b.name });
    const out = sink();
    expect(await runGroup({ ...base(), action: "rename", title: "Deye\nbattery review", out, err: sink() })).toBe(0);
    expect(app.received[0]!.body).toMatchObject({ action: "rename", name: "Deye battery review" });
    expect(out.text).toContain("title: Deye battery review");
    expect(notices).toEqual([]);
  });

  test("rename --asked tells the app the principal asked; plain rename does not", async () => {
    app.answer = (b) => ({ status: "ok", message: "renamed", name: b.name });
    expect(await runGroup({ ...base(), action: "rename", title: "Q4 VAT", asked: true, out: sink(), err: sink() })).toBe(0);
    expect(await runGroup({ ...base(), action: "rename", title: "Q4 VAT", out: sink(), err: sink() })).toBe(0);
    expect(app.received.map((r) => r.body.asked)).toEqual([true, undefined]);
  });

  test("no answer = the app is offline, exit 3", async () => {
    const out = sink();
    const code = await runGroup({ ...base(), waitS: 0.2, action: "remove_member", member: "Kai", out, err: sink() });
    expect(code).toBe(3);
    expect(out.text).toContain("timeout");
  });

  test("an answer from a non-principal is ignored", async () => {
    const stranger = generateIdentity();
    app.answer = (b) => {
      const wrap = appWrap(stranger, persona.publicKeyHex, { t: "result", requestId: b.requestId, status: "ok", message: "added" });
      for (const s of app.subscribers) s(wrap);
      return undefined;
    };
    expect(await runGroup({ ...base(), waitS: 0.3, action: "add_member", member: "Kai", out: sink(), err: sink() })).toBe(3);
  });

  test("refused outside a trusted turn, and outside a group", async () => {
    const err = sink();
    const untrusted = { ...ENV, PHANTOMBOT_TRUSTED: "" } as NodeJS.ProcessEnv;
    expect(await runGroup({ ...base(), env: untrusted, action: "add_member", member: "Kai", out: sink(), err })).toBe(1);
    expect(err.text).toContain("trusted turns only");
    const dm = { ...ENV, PHANTOMBOT_CONVERSATION: "phantomchat:abc" } as NodeJS.ProcessEnv;
    const err2 = sink();
    expect(await runGroup({ ...base(), env: dm, action: "rename", title: "x", out: sink(), err: err2 })).toBe(1);
    expect(err2.text).toContain("not in a PhantomChat group");
    expect(app.received).toHaveLength(0);
  });
});
