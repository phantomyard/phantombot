/**
 * Wiring for {@link postGroupMessage}: turn a (config, persona, conversation,
 * text) into one group message. Shared by `phantombot group post` and the
 * task-fire delivery in cli/tick.ts, so both resolve the persona's identity,
 * the relays, the group's member list and the failure reasons identically.
 */

import { type Config, personaDir } from "../config.ts";
import { loadPhantomchatPersonaConfig } from "../channels/phantomchat/personaStore.ts";
import {
  defaultGroupPostSend,
  type GroupPostSend,
  resolveGroupTarget,
} from "../channels/phantomchat/groupPost.ts";
import type { LocalToolsPool } from "../channels/phantomchat/localTools.ts";

export interface PostGroupMessageInput {
  config: Config;
  persona: string;
  /** Conversation key (`phantomchat:group:<id>`) or a bare group id. */
  conversation: string;
  /** The exact text to publish. Never carries an "@" for a loop card. */
  text: string;
  /** Test seams. */
  makePool?: (secretKey: Uint8Array) => LocalToolsPool | Promise<LocalToolsPool>;
  send?: GroupPostSend;
}

export type PostGroupMessageResult =
  | { ok: true; conversation: string; members: number }
  | {
      ok: false;
      /** `left` / `unknown-group` mean the loop has no group any more. */
      reason:
        | "no-channel"
        | "bad-conversation"
        | "unknown-group"
        | "left"
        | "send-failed";
      error: string;
    };

/** Post one plain message into a PhantomChat group as `persona`. */
export async function postGroupMessage(
  input: PostGroupMessageInput,
): Promise<PostGroupMessageResult> {
  const agentDir = personaDir(input.config, input.persona);
  const pc = loadPhantomchatPersonaConfig(agentDir);
  if (!pc) {
    return {
      ok: false,
      reason: "no-channel",
      error: `persona '${input.persona}' has no PhantomChat channel (no phantomchat.json)`,
    };
  }
  const target = resolveGroupTarget(agentDir, input.conversation);
  if (!target.ok) {
    return {
      ok: false,
      reason: target.problem,
      error:
        target.problem === "left"
          ? `${input.conversation}: this phantom was removed from the group`
          : target.problem === "unknown-group"
            ? `${input.conversation}: no member list for this group (no turn taken there yet)`
            : `${input.conversation}: not a PhantomChat group`,
    };
  }
  // A live listener owns the persona's identity; a one-shot send must still
  // tear its own pool down, so it borrows the same AuthGuarded pool the other
  // out-of-loop senders use.
  const { defaultPool } = await import("./device.ts");
  const { pool, destroy } = input.makePool
    ? { pool: await input.makePool(pc.identity.secretKey), destroy: () => {} }
    : await defaultPool(pc.identity.secretKey);
  try {
    await (input.send ?? defaultGroupPostSend)({
      secretKey: pc.identity.secretKey,
      relays: pc.relays,
      pool,
      groupId: target.target.groupId,
      members: target.target.members,
      text: input.text,
    });
    return { ok: true, conversation: target.target.conversation, members: target.target.members.length };
  } catch (e) {
    return { ok: false, reason: "send-failed", error: (e as Error).message };
  } finally {
    try {
      pool.close(pc.relays);
    } finally {
      destroy();
    }
  }
}
