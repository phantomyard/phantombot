/**
 * Phantom group requests, phantom side. Wire contract and rules:
 * phantomchat docs/GROUP-REQUESTS.md.
 *
 * A phantom cannot change a PhantomChat group itself: membership and group info
 * are admin-only on every device. So it ASKS its principal's app, which makes
 * the change as the group's admin after checking the rules (requester is a
 * member and a Phantom contact; only Phantom contacts are added or removed,
 * never a person; only a session is renamed, and never once a person chose its
 * title). The app answers every live request, so the phantom always knows what
 * happened, and silence means the principal's app is offline.
 *
 *   NIP-17 rumors carrying ["phantomchat-group-request", "1"] and
 *   ["control", "true"] (no `group` tag), to the other party only.
 *
 *   phantom → app:  {t:"request", requestId, groupId, action, target?, name?, asked?}
 *   app → phantom:  {t:"result", requestId, status, message, target?, members?, name?}
 *
 * Like localTools.ts this module is stateless: `phantombot group` opens its own
 * short-lived pool as the persona, so it works from any harness with a shell.
 * The daemon's channel drops these rumors before its turn pipeline
 * (`isGroupRequestRumor`).
 */

import { randomBytes } from "node:crypto";

import {
  createGiftWrap,
  createRumor,
  createSeal,
  isV2Event,
  type NTNostrEvent,
  unwrapNip17Message,
  unwrapV2,
} from "../../lib/nostrCrypto.ts";
import { CONTROL_TAG, type LocalToolsPool } from "./localTools.ts";

export const GROUP_REQUEST_TAG = ["phantomchat-group-request", "1"] as const;
export const GROUP_REQUEST_TYPE = "phantomchat-group-request";

export const GROUP_ACTIONS = ["add_member", "remove_member", "rename"] as const;
export type GroupAction = (typeof GROUP_ACTIONS)[number];

/** Session titles a phantom proposes: the app caps at 128; we ask for less. */
export const TITLE_MAX = 80;
/** How long to wait for the principal's app to answer. */
export const DEFAULT_ANSWER_MS = 20_000;

const REQUEST_ID = /^[\w-]{1,64}$/;
const GROUP_ID = /^[0-9a-f]{16,256}$/;
const HEX64 = /^[0-9a-f]{64}$/;

export interface GroupRequest {
  t: "request";
  requestId: string;
  groupId: string;
  action: GroupAction;
  target?: string;
  name?: string;
  /** rename: the principal asked for it in this conversation. The app then
   *  renames a session even after a person chose its title, or a group, and
   *  records the title as the principal's (later automatic renames refuse). */
  asked?: true;
}

export interface GroupRequestResult {
  status: "ok" | "refused" | "error" | "timeout";
  message: string;
  target?: string;
  members?: string[];
  name?: string;
  /** Hex pubkey of the principal whose app answered. */
  answeredBy?: string;
}

function hasTag(tags: unknown, tag: readonly string[]): boolean {
  return (
    Array.isArray(tags) &&
    tags.some((t) => Array.isArray(t) && t[0] === tag[0] && t[1] === tag[1])
  );
}

/** Keyed on the TAG, so a malformed body is still recognised and dropped. */
export function isGroupRequestRumor(rumor: { tags?: unknown }): boolean {
  return (
    Array.isArray(rumor.tags) &&
    rumor.tags.some((t) => Array.isArray(t) && t[0] === GROUP_REQUEST_TAG[0])
  );
}

/** One line, no control or bidi characters, capped. */
export function cleanTitle(name: string): string {
  return name
    .replace(/[\u0000-\u001f\u007f-\u009f\u200b-\u200f\u2028-\u202e\u2066-\u2069]/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, TITLE_MAX)
    .trim();
}

export function newRequestId(): string {
  return randomBytes(18).toString("base64url");
}

/** Build a validated request. Throws on anything the app would refuse anyway. */
export function buildRequest(input: {
  groupId: string;
  action: string;
  target?: string;
  name?: string;
  /** rename only: the principal asked for this rename. */
  asked?: boolean;
  requestId?: string;
}): GroupRequest {
  if (!(GROUP_ACTIONS as readonly string[]).includes(input.action)) {
    throw new Error(`unknown action '${input.action}' (one of: ${GROUP_ACTIONS.join(", ")})`);
  }
  const groupId = input.groupId.trim().toLowerCase();
  if (!GROUP_ID.test(groupId)) throw new Error(`not a PhantomChat group id: ${input.groupId}`);
  const requestId = input.requestId ?? newRequestId();
  if (!REQUEST_ID.test(requestId)) throw new Error(`bad request id: ${requestId}`);
  const action = input.action as GroupAction;
  if (action === "rename") {
    const name = cleanTitle(input.name ?? "");
    if (!name) throw new Error("rename needs a title");
    return { t: "request", requestId, groupId, action, name, ...(input.asked ? { asked: true as const } : {}) };
  }
  if (input.asked) throw new Error("asked applies to rename only");
  const target = (input.target ?? "").trim().replace(/^@/, "");
  if (!target) throw new Error(`${action} needs a member: a name, npub or hex pubkey`);
  return { t: "request", requestId, groupId, action, target: target.slice(0, 256) };
}

/** Parse an app → phantom answer for `requestId`; undefined for anything else. */
export function parseResult(content: string, requestId: string): GroupRequestResult | undefined {
  let p: Record<string, unknown>;
  try {
    const v = JSON.parse(content);
    if (!v || typeof v !== "object" || Array.isArray(v)) return undefined;
    p = v as Record<string, unknown>;
  } catch {
    return undefined;
  }
  if (p.type !== GROUP_REQUEST_TYPE || p.t !== "result" || p.requestId !== requestId) return undefined;
  const status = p.status;
  if (status !== "ok" && status !== "refused" && status !== "error") return undefined;
  return {
    status,
    message: typeof p.message === "string" ? p.message.slice(0, 500) : "",
    ...(typeof p.target === "string" && HEX64.test(p.target) ? { target: p.target } : {}),
    ...(Array.isArray(p.members)
      ? { members: p.members.filter((h): h is string => typeof h === "string" && HEX64.test(h)) }
      : {}),
    ...(typeof p.name === "string" ? { name: p.name.slice(0, 200) } : {}),
  };
}

/** Gift-wrap one request for `recipientHex` ONLY (no self copy). */
export function wrapGroupRequest(
  senderSk: Uint8Array,
  recipientHex: string,
  request: GroupRequest,
): NTNostrEvent {
  const content = JSON.stringify({ type: GROUP_REQUEST_TYPE, ...request });
  const rumor = createRumor(content, senderSk, [
    ["p", recipientHex],
    [...GROUP_REQUEST_TAG],
    [...CONTROL_TAG],
  ]);
  const seal = createSeal(rumor, senderSk, recipientHex);
  return createGiftWrap(seal, recipientHex) as unknown as NTNostrEvent;
}

export interface GroupRequestClientOptions {
  secretKey: Uint8Array;
  publicKeyHex: string;
  relays: string[];
  /** Allow-listed principals (lowercase hex). Only they are asked and heard. */
  principalsHex: string[];
  pool: LocalToolsPool;
  now?: () => number;
}

/**
 * Send one request to every principal's app and wait for the first answer.
 * Each principal's app checks whether its account admins the group; the one
 * that does makes the change, any other refuses. So an `ok` wins over a
 * refusal, and a refusal is reported only when every principal refused (or
 * the wait ran out after at least one did).
 */
export async function sendGroupRequest(
  opts: GroupRequestClientOptions,
  request: GroupRequest,
  waitMs: number = DEFAULT_ANSWER_MS,
): Promise<GroupRequestResult> {
  const principals = [...new Set(opts.principalsHex.map((h) => h.toLowerCase()))];
  const since = Math.floor((opts.now?.() ?? Date.now()) / 1000) - 60;
  const seen = new Set<string>();
  const answers = new Map<string, GroupRequestResult>();
  let finish: ((r: GroupRequestResult) => void) | undefined;
  const done = new Promise<GroupRequestResult>((resolve) => {
    finish = resolve;
  });
  const settleIfDecided = (): void => {
    const ok = [...answers.values()].find((a) => a.status === "ok");
    if (ok) return finish?.(ok);
    if (answers.size >= principals.length) {
      return finish?.([...answers.values()].find((a) => a.status === "error") ?? [...answers.values()][0]!);
    }
  };
  const sub = opts.pool.subscribeMany(
    opts.relays,
    // NIP-59 lets a wrap's created_at sit up to two days in the past.
    { kinds: [1059], "#p": [opts.publicKeyHex], since: since - 2 * 86_400 },
    {
      onevent: (event) => {
        if (seen.has(event.id)) return;
        seen.add(event.id);
        void (async () => {
          let rumor: { pubkey: string; tags?: unknown; content: string };
          try {
            rumor = isV2Event(event)
              ? await unwrapV2(event, opts.secretKey)
              : unwrapNip17Message(event, opts.secretKey);
          } catch {
            return;
          }
          const sender = rumor.pubkey.toLowerCase();
          if (!principals.includes(sender) || !hasTag(rumor.tags, GROUP_REQUEST_TAG)) return;
          const result = parseResult(rumor.content, request.requestId);
          if (!result) return;
          answers.set(sender, { ...result, answeredBy: sender });
          settleIfDecided();
        })();
      },
    },
  );
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const wraps = principals.map((p) => wrapGroupRequest(opts.secretKey, p, request));
    const sent = await Promise.all(
      wraps.map((w) => Promise.any(opts.pool.publish(opts.relays, w)).then(() => true, () => false)),
    );
    if (!sent.some(Boolean)) return { status: "error", message: "no relay accepted the request" };
    const timedOut = new Promise<GroupRequestResult>((resolve) => {
      timer = setTimeout(() => {
        const first = [...answers.values()][0];
        resolve(
          first ?? {
            status: "timeout",
            message: "no answer from the principal's app (it is not running, or is an older version)",
          },
        );
      }, waitMs);
    });
    return await Promise.race([done, timedOut]);
  } finally {
    clearTimeout(timer);
    sub.close();
  }
}
