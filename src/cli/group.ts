/**
 * `phantombot group` — ask the principal's PhantomChat app to change the group
 * or session this turn is in. Protocol and rules:
 * src/channels/phantomchat/groupRequests.ts (phantomchat docs/GROUP-REQUESTS.md).
 *
 *   phantombot group add <member>        # add a phantom (name, npub or hex)
 *   phantombot group remove <member>     # remove a phantom (yourself included)
 *   phantombot group rename <title>      # retitle the session you are in
 *   phantombot group rename <title> --asked   # the principal asked: group or session
 *
 * The app makes the change as the group's admin after checking the rules: only
 * Phantom contacts are added or removed, never a person; only a session is
 * renamed, and never once a person chose its title. A member change is then
 * announced in the group by this phantom, so every member sees who did it.
 *
 * Trusted tier only, like `phantombot device`.
 */

import { defineCommand } from "citty";

import { type Config, loadConfig, personaDir } from "../config.ts";
import { loadPhantomchatPersonaConfig } from "../channels/phantomchat/personaStore.ts";
import { groupIdForConversation, type LocalToolsPool } from "../channels/phantomchat/localTools.ts";
import {
  buildRequest,
  DEFAULT_ANSWER_MS,
  type GroupAction,
  type GroupRequestResult,
  sendGroupRequest,
} from "../channels/phantomchat/groupRequests.ts";
import { npubEncode } from "../lib/nostrIdentity.ts";
import { postGroupMessage } from "./groupPost.ts";
import { defaultPool, EXIT_UNAVAILABLE, untrustedReason } from "./device.ts";

/** Post one plain message into a group as the persona. Injectable for tests. */
export type GroupNoticeSend = (args: {
  secretKey: Uint8Array;
  relays: string[];
  pool: LocalToolsPool;
  groupId: string;
  members: string[];
  text: string;
}) => Promise<void>;

const defaultNoticeSend: GroupNoticeSend = async ({ secretKey, relays, pool, groupId, members, text }) => {
  const { SimplePoolPhantomchatTransport } = await import("../channels/phantomchat/transport.ts");
  const transport = new SimplePoolPhantomchatTransport(
    secretKey,
    relays,
    pool as unknown as ConstructorParameters<typeof SimplePoolPhantomchatTransport>[2],
  );
  await transport.sendGroupMessage(groupId, members, text);
  await transport.flush();
};

export interface GroupRunInput {
  action: GroupAction;
  /** add/remove: a name, npub or hex pubkey. */
  member?: string;
  /** rename: the new title. */
  title?: string;
  /** rename: the principal asked for it here (overrides their own title lock). */
  asked?: boolean;
  /** PhantomChat group id; default from PHANTOMBOT_CONVERSATION. */
  group?: string;
  persona?: string;
  /** Seconds to wait for the app's answer. */
  waitS?: number;
  json?: boolean;
  env?: NodeJS.ProcessEnv;
  out?: (s: string) => void;
  err?: (s: string) => void;
  /** Test seams. */
  config?: Config;
  makePool?: (secretKey: Uint8Array) => LocalToolsPool | Promise<LocalToolsPool>;
  sendNotice?: GroupNoticeSend;
}

/** How a member is named in the group notice: the name used, else a short npub. */
function memberLabel(ref: string, hex: string | undefined): string {
  const r = ref.trim().replace(/^@/, "");
  const looksLikeKey = /^[0-9a-f]{64}$/i.test(r) || r.toLowerCase().startsWith("npub1");
  if (!looksLikeKey && r) return r.slice(0, 64);
  return hex ? `${npubEncode(hex).slice(0, 16)}…` : r.slice(0, 16);
}

export function exitCodeForGroup(r: GroupRequestResult): number {
  if (r.status === "ok") return 0;
  if (r.status === "timeout") return EXIT_UNAVAILABLE;
  return 1;
}

export async function runGroup(input: GroupRunInput): Promise<number> {
  const out = input.out ?? ((s) => process.stdout.write(s));
  const err = input.err ?? ((s) => process.stderr.write(s));
  const env = input.env ?? process.env;
  const why = untrustedReason(env);
  if (why) {
    err(`refused: ${why}; group changes are for trusted turns only\n`);
    return 1;
  }
  const groupId = input.group || groupIdForConversation(env.PHANTOMBOT_CONVERSATION);
  if (!groupId) {
    err("not in a PhantomChat group or session (pass --group <id>)\n");
    return 1;
  }
  let request;
  try {
    request = buildRequest({ groupId, action: input.action, target: input.member, name: input.title, asked: input.asked });
  } catch (e) {
    err(`${(e as Error).message}\n`);
    return 1;
  }
  const config = input.config ?? (await loadConfig());
  const persona = input.persona || env.PHANTOMBOT_PERSONA || config.defaultPersona;
  const pc = loadPhantomchatPersonaConfig(personaDir(config, persona));
  if (!pc) {
    err(`persona '${persona}' has no PhantomChat channel (no phantomchat.json)\n`);
    return 1;
  }
  if (pc.allowedHex.length === 0) {
    err(`persona '${persona}' has no allowed principal npub\n`);
    return 1;
  }
  const { pool, destroy } = input.makePool
    ? { pool: await input.makePool(pc.identity.secretKey), destroy: () => {} }
    : await defaultPool(pc.identity.secretKey);
  try {
    const result = await sendGroupRequest(
      {
        secretKey: pc.identity.secretKey,
        publicKeyHex: pc.identity.publicKeyHex,
        relays: pc.relays,
        principalsHex: pc.allowedHex,
        pool,
      },
      request,
      input.waitS === undefined ? DEFAULT_ANSWER_MS : Math.round(input.waitS * 1000),
    );

    // A member change the app actually made is announced in the group, as
    // this phantom, so every member sees who did it. No "@": a notice is not
    // a handoff and must wake nobody.
    let announced = false;
    const changed = result.status === "ok" && (result.message === "added" || result.message === "removed");
    if (changed && request.target && result.members && result.members.length > 0) {
      const who = memberLabel(request.target, result.target);
      const text =
        result.message === "added"
          ? `Added ${who} to this group (as a phantom, through the admin's app).`
          : `Removed ${who} from this group (as a phantom, through the admin's app).`;
      try {
        await (input.sendNotice ?? defaultNoticeSend)({
          secretKey: pc.identity.secretKey,
          relays: pc.relays,
          pool,
          groupId,
          members: result.members,
          text,
        });
        announced = true;
      } catch (e) {
        err(`change made, but the group notice was not sent: ${(e as Error).message}\n`);
      }
    }

    if (input.json) {
      out(`${JSON.stringify({ ...result, ...(changed ? { announced } : {}) })}\n`);
    } else {
      const detail = result.message ? `: ${result.message}` : "";
      out(`${result.status}${detail}\n`);
      if (result.name) out(`title: ${result.name}\n`);
      if (result.members) out(`members: ${result.members.length}\n`);
      if (announced) out("the group was told\n");
    }
    return exitCodeForGroup(result);
  } finally {
    try {
      pool.close(pc.relays);
    } finally {
      destroy();
    }
  }
}

export interface GroupPostInput {
  /** The exact text to publish in the group. */
  message: string;
  /** Group id or conversation key (default PHANTOMBOT_CONVERSATION). */
  group?: string;
  persona?: string;
  /** Test seams. */
  env?: NodeJS.ProcessEnv;
  config?: Config;
  makePool?: Parameters<typeof postGroupMessage>[0]["makePool"];
  send?: Parameters<typeof postGroupMessage>[0]["send"];
  out?: (s: string) => void;
  err?: (s: string) => void;
}

/**
 * `phantombot group post "<text>"` — publish ONE plain message in a group as
 * this persona, from outside a turn: the same message a group-bound task
 * posts on each fire, available by hand.
 *
 * Trusted tier only, like `phantombot group add/rename`: posting here speaks
 * to the whole group, so a sandboxed or untrusted turn may not do it.
 */
export async function runGroupPost(input: GroupPostInput): Promise<number> {
  const out = input.out ?? ((s) => process.stdout.write(s));
  const err = input.err ?? ((s) => process.stderr.write(s));
  const env = input.env ?? process.env;
  const why = untrustedReason(env);
  if (why) {
    err(`refused: ${why}; posting into a group is for trusted turns only\n`);
    return 1;
  }
  const text = input.message ?? "";
  if (text.trim().length === 0) {
    err("nothing to post — pass a message\n");
    return 2;
  }
  const conversation = input.group || env.PHANTOMBOT_CONVERSATION;
  if (!conversation) {
    err("not in a PhantomChat group or session (pass --group <id>)\n");
    return 1;
  }
  const config = input.config ?? (await loadConfig());
  const persona = input.persona || env.PHANTOMBOT_PERSONA || config.defaultPersona;
  const result = await postGroupMessage({
    config,
    persona,
    conversation,
    text,
    ...(input.makePool ? { makePool: input.makePool } : {}),
    ...(input.send ? { send: input.send } : {}),
  });
  if (!result.ok) {
    err(`post failed: ${result.error}\n`);
    return 1;
  }
  out(`posted in ${result.conversation} (${result.members} members)\n`);
  return 0;
}

const PERSONA_HELP = "Persona (default PHANTOMBOT_PERSONA, then the default persona).";
const COMMON_ARGS = {
  group: { type: "string", description: "PhantomChat group id (default: from PHANTOMBOT_CONVERSATION)." },
  wait: { type: "string", description: "Seconds to wait for the app's answer (default 20)." },
  persona: { type: "string", description: PERSONA_HELP },
  json: { type: "boolean", description: "Print the app's answer as JSON." },
} as const;

const ASKED_ARG = {
  asked: {
    type: "boolean",
    description: "Your principal asked for this rename here: renames a group, or a session a person titled.",
  },
} as const;

function sub(action: GroupAction, positional: "member" | "title", description: string, argHelp: string) {
  return defineCommand({
    meta: { name: action === "add_member" ? "add" : action === "remove_member" ? "remove" : "rename", description },
    args: {
      [positional]: { type: "positional", required: true, description: argHelp },
      ...COMMON_ARGS,
      ...(action === "rename" ? ASKED_ARG : {}),
    },
    async run({ args }) {
      const a = args as Record<string, unknown>;
      process.exitCode = await runGroup({
        action,
        ...(positional === "member" ? { member: String(a.member) } : { title: String(a.title) }),
        ...(a.asked ? { asked: true } : {}),
        group: a.group as string | undefined,
        persona: a.persona as string | undefined,
        waitS: a.wait === undefined ? undefined : Number(a.wait),
        json: Boolean(a.json),
      });
    },
  });
}

export default defineCommand({
  meta: {
    name: "group",
    description:
      "Post into a PhantomChat group, or ask your principal's app to add or remove a phantom or rename this session.",
  },
  subCommands: {
    add: sub("add_member", "member", "Add a phantom to this group (never a person). Exit 3 = app offline.", "Phantom contact name, npub or hex."),
    remove: sub("remove_member", "member", "Remove a phantom from this group, yourself included (never a person).", "Phantom contact name, npub or hex."),
    rename: sub("rename", "title", "Retitle this session (never once a person chose its title); with --asked, the group or session your principal asked you to rename.", "The new title (short)."),
    post: defineCommand({
      meta: {
        name: "post",
        description:
          "Post one plain message into the group as this phantom, from outside a turn (what a group-bound task posts on each fire). Trusted turns only. The text is sent as a plain group message: no @, so it wakes nobody.",
      },
      args: {
        message: { type: "positional", required: true, description: "The exact text to post." },
        group: { type: "string", description: "Group id or conversation key (default: this turn's PhantomChat group)." },
        persona: { type: "string", description: PERSONA_HELP },
      },
      async run({ args }) {
        const a = args as Record<string, unknown>;
        process.exitCode = await runGroupPost({
          message: String(a.message),
          group: a.group as string | undefined,
          persona: a.persona as string | undefined,
        });
      },
    }),
  },
});
