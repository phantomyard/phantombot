/**
 * Post ONE plain message into a PhantomChat group as the persona, from outside
 * a live listener loop.
 *
 * Why this exists: a scheduled task's fire used to reach only
 * `phantombot notify`, which is the principal's DM — a group loop (work
 * @mentioned in a group, carried on by a timer) had no voice in the group it
 * works in. This is that voice: the same one-shot primitive `oneShotSend.ts`
 * gives a DM, for a group.
 *
 * Addressing: a group has no address of its own in the protocol — a message is
 * gift-wrapped per member — so the member list comes from the CURRENT roster
 * the live listener keeps persisted on membership changes
 * (`GroupStateStore.roster`), falling back to the member list last shown on a
 * turn (`seen`) for state written before the roster was tracked. A group this
 * persona has never taken a turn in has no member list and cannot be posted to.
 *
 * Wake-free by construction: the text is sent as a plain group message, never
 * with an "@", so it wakes no teammate and spends none of the phantom handoff
 * budget (server.ts#admitPhantomWake counts only a message that @mentions
 * another phantom). The caller decides the wording; this module adds nothing.
 */

import { GroupStateStore } from "./groupState.ts";
import { groupIdForConversation, type LocalToolsPool } from "./localTools.ts";

/** The conversation key a PhantomChat group turn runs under. */
export const GROUP_CONVERSATION_PREFIX = "phantomchat:group:";

/**
 * Normalise a group reference to its conversation key: a key passes through,
 * a bare group id is scoped to a PhantomChat group, anything else is refused
 * (a DM or another channel is not a group).
 */
export function groupConversation(ref: string | undefined): string | undefined {
  const r = ref?.trim();
  if (!r) return undefined;
  if (r.startsWith(GROUP_CONVERSATION_PREFIX)) {
    return r.length > GROUP_CONVERSATION_PREFIX.length ? r : undefined;
  }
  // A bare group id: no separator of its own, or it is not one.
  if (/[:/\s]/.test(r)) return undefined;
  return `${GROUP_CONVERSATION_PREFIX}${r}`;
}

export interface GroupTarget {
  /** `phantomchat:group:<groupId>` — what a task's deliver_to holds. */
  conversation: string;
  groupId: string;
  /** The current member list (self excluded by the transport). */
  members: string[];
}

/** Why a group cannot be posted to right now. */
export type GroupTargetProblem = "bad-conversation" | "unknown-group" | "left";

/**
 * Resolve a group reference to what a send needs, from the persona's persisted
 * group state (its agent dir). Undefined/left/never-seen groups return a reason
 * instead: a phantom that was removed from a group must not post into it.
 */
export function resolveGroupTarget(
  agentDir: string,
  ref: string | undefined,
): { ok: true; target: GroupTarget } | { ok: false; problem: GroupTargetProblem } {
  const conversation = groupConversation(ref);
  if (!conversation) return { ok: false, problem: "bad-conversation" };
  const groupId = groupIdForConversation(conversation);
  if (!groupId) return { ok: false, problem: "bad-conversation" };
  const state = new GroupStateStore(agentDir);
  if (state.left(conversation)) return { ok: false, problem: "left" };
  const members = state.roster(conversation) ?? state.seen(conversation);
  if (!members || members.length === 0) return { ok: false, problem: "unknown-group" };
  return { ok: true, target: { conversation, groupId, members } };
}

/** Publish `text` to a group as the persona. Injectable so tests never open sockets. */
export type GroupPostSend = (args: {
  secretKey: Uint8Array;
  relays: string[];
  pool: LocalToolsPool;
  groupId: string;
  members: string[];
  text: string;
}) => Promise<void>;

export const defaultGroupPostSend: GroupPostSend = async ({
  secretKey,
  relays,
  pool,
  groupId,
  members,
  text,
}) => {
  const { SimplePoolPhantomchatTransport } = await import("./transport.ts");
  const transport = new SimplePoolPhantomchatTransport(
    secretKey,
    relays,
    pool as unknown as ConstructorParameters<typeof SimplePoolPhantomchatTransport>[2],
  );
  try {
    await transport.sendGroupMessage(groupId, members, text);
    // sendGroupMessage returns on the first relay accept — let the others
    // finish so a one-shot post keeps its redundant copies.
    await transport.flush();
  } finally {
    transport.close();
  }
};
