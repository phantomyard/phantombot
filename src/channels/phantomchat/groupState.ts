/**
 * What a phantom remembers about its PhantomChat groups across a restart: each
 * group's name, the member list it was last shown, whether it is a session,
 * and how many turns this phantom has taken there (for the retitle nudge). One small file per
 * persona, `<personaDir>/phantomchat-groups.json`. Losing it costs a missing
 * name and one missed "changed since" line, so every failure is logged and
 * survived.
 */

import { readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { log } from "../../lib/logger.ts";
import { GROUP_NAME_MAX, groupLabel } from "../core/groupContext.ts";

export const GROUP_STATE_FILE = "phantomchat-groups.json";
/** Groups remembered; past this the longest-untouched one is forgotten. */
const GROUPS_MAX = 500;

interface GroupState {
  name?: string;
  /** Source-event time (unix seconds) of `name`: an older event never wins. */
  nameAt?: number;
  /** Member hexes as of the last turn this phantom took here. */
  seen?: string[];
  /** The CURRENT member hexes, kept up to date from the principal's
   *  membership controls and messages — not just what a turn last showed.
   *  A group-bound task's outbound post encrypts to this list, so a member
   *  added or removed between turns gets (or stops getting) the loop cards. */
  roster?: string[];
  /** Source-event time of the last FULL member list in unix MILLISECONDS (the
   *  listener's `rumorInstant`), when it came stamped: an older full list never
   *  overrides a newer one, across a listener restart too (the in-memory
   *  ordering is gone by then). A per-member removal NEVER moves this — see
   *  `removedAt`. */
  rosterAt?: number;
  /** Per-member removal times (member hex -> unix MILLISECONDS), kept apart
   *  from `rosterAt`: one member's removal must not make an earlier removal of
   *  another member look older than the list and be ignored, leaving a revoked
   *  member on the recipient list a group-bound post encrypts to. A removal
   *  older than `rosterAt` is superseded by that full list. */
  removedAt?: Record<string, number>;
  /** The conversation's class, from the principal's `group_create`. */
  kind?: GroupKind;
  /** Turns this phantom has taken here (counted from this feature on). */
  turns?: number;
  /** The title when the retitle nudge was first given: once the title moves
   *  off it (the phantom's rename, or a person's), the nudge stops. */
  nudgedName?: string;
  /** The app's admin removed THIS phantom from the group (or session). A
   *  group-bound task loop reads this to stop itself: a phantom that was
   *  taken out of a group must not keep posting its progress there. Cleared
   *  the moment the phantom takes a turn in the group again (it was re-added). */
  left?: boolean;
}

export type GroupKind = "session" | "group";

/**
 * The persisted key for a conversation. The live listener keys its state by
 * the raw channel conversation id (`group:<id>`); a task, `group post` or the
 * environment carries the persona-facing key (`phantomchat:group:<id>`). They
 * name the same group, so both resolve to the one persisted entry.
 */
export function groupStateKey(conversationId: string): string {
  return conversationId.startsWith("phantomchat:")
    ? conversationId.slice("phantomchat:".length)
    : conversationId;
}

const sameTimes = (
  a: Record<string, number> | undefined,
  b: Record<string, number> | undefined,
): boolean => {
  const ka = Object.keys(a ?? {});
  const kb = Object.keys(b ?? {});
  return ka.length === kb.length && ka.every((k) => a?.[k] === b?.[k]);
};

export class GroupStateStore {
  private readonly groups = new Map<string, GroupState>();
  private readonly path: string;

  constructor(personaDir: string) {
    this.path = join(personaDir, GROUP_STATE_FILE);
    try {
      const parsed = JSON.parse(readFileSync(this.path, "utf8")) as Record<string, unknown>;
      for (const [id, raw] of Object.entries(parsed ?? {})) {
        if (!raw || typeof raw !== "object") continue;
        const r = raw as Record<string, unknown>;
        this.groups.set(groupStateKey(id), {
          ...(typeof r.name === "string" && Number.isFinite(r.nameAt)
            ? { name: groupLabel(r.name, GROUP_NAME_MAX), nameAt: r.nameAt as number }
            : {}),
          ...(Array.isArray(r.seen)
            ? { seen: r.seen.filter((h): h is string => typeof h === "string") }
            : {}),
          ...(Array.isArray(r.roster)
            ? { roster: r.roster.filter((h): h is string => typeof h === "string") }
            : {}),
          ...(typeof r.rosterAt === "number" && Number.isFinite(r.rosterAt)
            ? { rosterAt: r.rosterAt }
            : {}),
          ...(r.removedAt && typeof r.removedAt === "object"
            ? {
                removedAt: Object.fromEntries(
                  Object.entries(r.removedAt as Record<string, unknown>)
                    .filter(([, v]) => typeof v === "number" && Number.isFinite(v))
                    .map(([h, v]) => [h.toLowerCase(), v as number]),
                ),
              }
            : {}),
          ...(r.kind === "session" || r.kind === "group" ? { kind: r.kind } : {}),
          ...(Number.isInteger(r.turns) && (r.turns as number) > 0 ? { turns: r.turns as number } : {}),
          ...(typeof r.nudgedName === "string" ? { nudgedName: r.nudgedName } : {}),
          ...(r.left === true ? { left: true } : {}),
        });
      }
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "ENOENT") {
        log.warn("phantomchat: group state unreadable, starting empty", {
          error: (e as Error).message,
        });
      }
    }
  }

  name(conversationId: string): string | undefined {
    return this.groups.get(groupStateKey(conversationId))?.name;
  }

  seen(conversationId: string): string[] | undefined {
    return this.groups.get(groupStateKey(conversationId))?.seen;
  }

  /** The current roster (updated on membership changes), if known. */
  roster(conversationId: string): string[] | undefined {
    return this.groups.get(groupStateKey(conversationId))?.roster;
  }

  /** The source-event time `roster` was recorded at, when it was stamped. */
  rosterAt(conversationId: string): number | undefined {
    return this.groups.get(groupStateKey(conversationId))?.rosterAt;
  }

  /** Per-member removal times recorded for a group (member hex -> unix ms). */
  removals(conversationId: string): Record<string, number> | undefined {
    return this.groups.get(groupStateKey(conversationId))?.removedAt;
  }

  /** Record one member's removal at `at` (unix ms) and drop them from the
   *  stored roster. The time is kept PER MEMBER, never as the roster's own
   *  stamp: `rosterAt` is the last FULL list's time, so an out-of-order (but
   *  still post-list) removal of a second member still wins. A removal older
   *  than that full list is superseded by it and ignored. Returns true when
   *  the stored roster changed. */
  applyRemoval(conversationId: string, memberHex: string, at: number): boolean {
    const key = groupStateKey(conversationId);
    const prev = this.groups.get(key);
    // A group last written before `roster` existed holds only the member list
    // a turn was shown (`seen`). That list is still what a group-bound post
    // encrypts to (resolveGroupTarget falls back to it), so a removal must
    // apply to it and materialise a real roster from it.
    const base = prev?.roster ?? prev?.seen;
    if (!prev || !base) return false;
    if (prev.rosterAt !== undefined && at < prev.rosterAt) return false;
    const hex = memberHex.toLowerCase();
    if (at <= (prev.removedAt?.[hex] ?? -Infinity)) return false;
    const removedAt = { ...(prev.removedAt ?? {}), [hex]: at };
    const roster = base.filter((h) => h.toLowerCase() !== hex);
    if (roster.length === base.length) {
      if (prev.roster) {
        // Not on the list (already out), but keep the time so an older full
        // list arriving later cannot put them back.
        this.put(key, { ...prev, removedAt });
        return false;
      }
      // Legacy snapshot without the member: promote it to a roster anyway so
      // the recipient list stops falling back to the stale `seen`.
      this.put(key, { ...prev, roster, removedAt });
      return true;
    }
    this.put(key, { ...prev, roster, removedAt });
    return true;
  }

  /** Record the current member list, independent of what a turn was shown.
   *  `at` is the source-event time of the FULL list (a control's own time, or
   *  a principal message's); an unstamped list clears the stamp. Per-member
   *  removals older than `at` are superseded and dropped. Ordering is the
   *  caller's call — see the server's persistRoster. */
  setRoster(conversationId: string, members: string[], at?: number): void {
    const key = groupStateKey(conversationId);
    const prev = this.groups.get(key);
    const kept = prev?.removedAt
      ? Object.fromEntries(
          Object.entries(prev.removedAt).filter(([, t]) => at === undefined || t >= at),
        )
      : undefined;
    const removedAt = kept && Object.keys(kept).length > 0 ? kept : undefined;
    if (
      prev?.roster && sameSet(prev.roster, members) && prev.rosterAt === at &&
      sameTimes(prev.removedAt, removedAt)
    ) return;
    const { rosterAt: _drop, removedAt: _dropRemoved, ...rest } = prev ?? {};
    this.put(key, {
      ...rest,
      roster: [...members],
      ...(at !== undefined ? { rosterAt: at } : {}),
      ...(removedAt ? { removedAt } : {}),
    });
  }

  kind(conversationId: string): GroupKind | undefined {
    return this.groups.get(groupStateKey(conversationId))?.kind;
  }

  setKind(conversationId: string, kind: GroupKind): void {
    const prev = this.groups.get(groupStateKey(conversationId));
    if (prev?.kind === kind) return;
    this.put(conversationId, { ...prev, kind });
  }

  /** Count one turn here; returns the new count (1 on the first). */
  countTurn(conversationId: string): number {
    const prev = this.groups.get(groupStateKey(conversationId));
    const turns = (prev?.turns ?? 0) + 1;
    this.put(conversationId, { ...prev, turns });
    return turns;
  }

  nudgedName(conversationId: string): string | undefined {
    return this.groups.get(groupStateKey(conversationId))?.nudgedName;
  }

  setNudgedName(conversationId: string, name: string): void {
    const prev = this.groups.get(groupStateKey(conversationId));
    if (prev?.nudgedName === name) return;
    this.put(conversationId, { ...prev, nudgedName: name });
  }

  setName(conversationId: string, name: string, at: number): void {
    const label = groupLabel(name, GROUP_NAME_MAX);
    if (!label) return;
    const prev = this.groups.get(groupStateKey(conversationId));
    if (prev?.nameAt !== undefined && at < prev.nameAt) return;
    if (prev?.name === label && prev.nameAt === at) return;
    this.put(conversationId, { ...prev, name: label, nameAt: at });
  }

  setSeen(conversationId: string, members: string[]): void {
    const prev = this.groups.get(groupStateKey(conversationId));
    // A turn in the group proves we are in it again, whatever we recorded
    // when the admin removed us.
    if (prev?.seen && sameSet(prev.seen, members) && !prev.left) return;
    const { left: _left, ...rest } = prev ?? {};
    this.put(conversationId, { ...rest, seen: [...members] });
  }

  /** Record that the admin removed this phantom from the group. */
  markLeft(conversationId: string): void {
    const key = groupStateKey(conversationId);
    const prev = this.groups.get(key);
    if (prev?.left) return;
    this.put(key, { ...prev, left: true });
  }

  /** The admin added this phantom back: clear the removal flag. */
  clearLeft(conversationId: string): void {
    const key = groupStateKey(conversationId);
    const prev = this.groups.get(key);
    if (!prev?.left) return;
    const { left: _left, ...rest } = prev;
    this.put(key, rest);
  }

  /** True when this phantom was removed from the group and has not been
   *  back since. Absent/false for a group it never left. */
  left(conversationId: string): boolean {
    return this.groups.get(groupStateKey(conversationId))?.left === true;
  }

  private put(conversationId: string, state: GroupState): void {
    const key = groupStateKey(conversationId);
    this.groups.delete(key);
    this.groups.set(key, state);
    while (this.groups.size > GROUPS_MAX) {
      this.groups.delete(this.groups.keys().next().value!);
    }
    try {
      const tmp = `${this.path}.${process.pid}.tmp`;
      writeFileSync(tmp, JSON.stringify(Object.fromEntries(this.groups)) + "\n", { mode: 0o600 });
      renameSync(tmp, this.path);
    } catch (e) {
      log.warn("phantomchat: group state not saved", { error: (e as Error).message });
    }
  }
}

function sameSet(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  const s = new Set(a);
  return b.every((h) => s.has(h));
}
