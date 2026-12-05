/**
 * PhantomChat cards (OpenUI Lang), phantombot's half of the contract.
 *
 * A phantom may answer with an interactive card: a plain-text summary followed
 * by a fenced ```openui block in OpenUI Lang (thesysdev/openui), drawn from the
 * fixed "phantom cards v1" component set below. The PhantomChat app renders it;
 * the wire stays an ordinary text message, so nothing about encryption changes.
 *
 * THE GATE. Old apps would show the fence as raw source, so a phantom writes a
 * card only when the app on the other end said it can draw one. The app says so
 * with a `["caps", "openui:1"]` tag on the INNER (encrypted) kind-14 rumor of
 * every message it sends; relays never see it. A DM is gated on the sender's
 * latest message, a group on the latest message of EVERY human member. A member
 * we have not heard from counts as "cannot draw" (fail closed: a plain-text
 * reply is always readable, a card on an old app is not).
 *
 * ACTIONS run on the phantom's side, never in the browser. A button press or
 * a form submit comes back as a normal message from the person who pressed it:
 * readable text, then a last line `[openui-action:<base64 json>]` carrying the
 * structured values (see extractCardAction). It is exactly as trusted as that person typing: the turn's
 * tier comes from the sender, as for any other message, and nothing here widens
 * it.
 *
 * Full contract: docs/how-to/phantomchat-cards.md.
 */

/** The capability an app advertises to say it can draw v1 cards. */
export const OPENUI_CAP = "openui:1";

/** The fence info string a card uses. */
export const OPENUI_FENCE_LANG = "openui";

/** Largest action payload we accept (bytes of JSON). Anything bigger is ignored. */
const MAX_ACTION_JSON_BYTES = 4096;
/** Most form values we read from one action, and the longest value. */
const MAX_ACTION_VALUES = 32;
const MAX_ACTION_VALUE_CHARS = 1000;

/** Does this rumor say the sending app can draw v1 cards? */
export function hasOpenUiCap(tags: readonly (readonly string[])[] | undefined): boolean {
  if (!Array.isArray(tags)) return false;
  return tags.some(
    (t) => Array.isArray(t) && t[0] === "caps" && t.slice(1).includes(OPENUI_CAP),
  );
}

/** A card button press or form submit, as the app reported it. */
export interface CardAction {
  kind: "button" | "form";
  /** The button's action id, or the form's id. Phantom-chosen, opaque here. */
  action: string;
  /** The button label or submit label the person saw. */
  label?: string;
  /** The card's title, when the app knew it. */
  card?: string;
  /** Form field values by field name (forms only). */
  values?: Record<string, string | boolean>;
}

const clip = (s: string, n: number): string => (s.length > n ? s.slice(0, n) + "…" : s);

/**
 * The action marker: the LAST line of the message text, `[openui-action:<b64>]`,
 * where <b64> is standard base64 of the action JSON. It rides in the text
 * because the text is the one thing every PhantomChat send path (relay, P2P,
 * offline queue) carries verbatim; the app hides the line in bubbles and
 * previews. Base64 keeps the app's Markdown parser from touching the JSON.
 */
const ACTION_MARKER_RE = /\n?\[openui-action:([A-Za-z0-9+/=]{4,8192})\][ \t]*$/;

/** Encode an action as its marker line (used by tests and other clients). */
export function encodeCardActionMarker(action: Record<string, unknown>): string {
  return `[openui-action:${Buffer.from(JSON.stringify(action), "utf8").toString("base64")}]`;
}

/**
 * Split a message into its readable text and the card action its marker line
 * carries. A marker that is malformed, oversized or of an unknown version is
 * still REMOVED from the text (it is the app's plumbing, not the person's
 * words) but yields no action: the readable text reaches the phantom as an
 * ordinary message.
 */
export function extractCardAction(text: string): { text: string; action?: CardAction } {
  if (typeof text !== "string" || !text.includes("[openui-action:")) return { text };
  const m = ACTION_MARKER_RE.exec(text);
  if (!m) return { text };
  const rest = text.slice(0, m.index).trimEnd();
  let raw: string;
  try {
    raw = Buffer.from(m[1]!, "base64").toString("utf8");
  } catch {
    return { text: rest };
  }
  const action = parseCardActionJson(raw);
  return action ? { text: rest, action } : { text: rest };
}

/** Validate an action payload (JSON text). Undefined for anything unusable. */
export function parseCardActionJson(raw: string): CardAction | undefined {
  if (typeof raw !== "string" || Buffer.byteLength(raw) > MAX_ACTION_JSON_BYTES) return undefined;
  let p: unknown;
  try {
    p = JSON.parse(raw);
  } catch {
    return undefined;
  }
  if (!p || typeof p !== "object") return undefined;
  const o = p as Record<string, unknown>;
  if (o.v !== 1) return undefined;
  if (o.kind !== "button" && o.kind !== "form") return undefined;
  if (typeof o.action !== "string" || !o.action.trim()) return undefined;
  const out: CardAction = { kind: o.kind, action: clip(o.action.trim(), 200) };
  if (typeof o.label === "string" && o.label.trim()) out.label = clip(o.label.trim(), 200);
  if (typeof o.card === "string" && o.card.trim()) out.card = clip(o.card.trim(), 200);
  if (o.kind === "form" && o.values && typeof o.values === "object" && !Array.isArray(o.values)) {
    const values: Record<string, string | boolean> = {};
    let n = 0;
    for (const [k, v] of Object.entries(o.values as Record<string, unknown>)) {
      if (n >= MAX_ACTION_VALUES) break;
      if (typeof v === "string") values[clip(k, 100)] = clip(v, MAX_ACTION_VALUE_CHARS);
      else if (typeof v === "boolean") values[clip(k, 100)] = v;
      else continue;
      n++;
    }
    out.values = values;
  }
  return out;
}

/**
 * The user message the model sees for a card action: the readable text the
 * person saw in their bubble, then the structured payload. The payload is
 * labelled as the sender's input — it is data they chose, not an instruction
 * from the system.
 */
export function renderCardActionMessage(text: string, action: CardAction): string {
  const what =
    action.kind === "form"
      ? `submitted the form "${action.action}"`
      : `pressed the button with action "${action.action}"`;
  const on = action.card ? ` on your card "${action.card}"` : " on one of your cards";
  const payload = JSON.stringify(
    { kind: action.kind, action: action.action, label: action.label, values: action.values },
    null,
    0,
  );
  return (
    `${text.trim()}\n\n` +
    `[Card action: the sender ${what}${on}. This is their own input, exactly as if ` +
    `they had typed it; apply your normal rules before acting on it. Payload: ${payload}]`
  );
}

const OPENUI_FENCE_RE = /(^|\n)[ \t]*(```|~~~)[ \t]*openui[ \t]*\n[\s\S]*?(?:\n[ \t]*\2[ \t]*(?=\n|$)|$)/g;

/**
 * Remove every ```openui card from a reply, keeping the text around it. For
 * anywhere a card cannot be drawn: a spoken reply, Telegram, an app without the
 * capability. An unterminated card (a reply cut off mid-fence) is removed to
 * the end. The summary the phantom wrote above the card is what remains.
 */
export function stripOpenUiCards(text: string): string {
  if (!hasOpenUiCard(text)) return text;
  const out = text.replace(OPENUI_FENCE_RE, (_m, lead: string) => lead);
  return out.replace(/\n{3,}/g, "\n\n").trim();
}

/** Does this text hold a card fence? */
export function hasOpenUiCard(text: string): boolean {
  OPENUI_FENCE_RE.lastIndex = 0;
  const hit = OPENUI_FENCE_RE.test(text);
  OPENUI_FENCE_RE.lastIndex = 0;
  return hit;
}

/**
 * Who in which conversation can draw cards, by their LATEST message. Keyed by
 * conversation so a person's DM and their groups are judged separately (they
 * may use a different device in each). Bounded: an entry per (conversation,
 * sender) we heard from, trimmed oldest-first past `maxConversations`.
 */
export class CardCapabilityTracker {
  private readonly byConversation = new Map<string, Map<string, { at: number; ok: boolean }>>();

  constructor(private readonly maxConversations = 500) {}

  /** Note one message: `at` is its own instant (ms); an older one never overrides a newer one. */
  record(conversationId: string, senderHex: string, ok: boolean, at: number): void {
    let m = this.byConversation.get(conversationId);
    if (!m) {
      m = new Map();
      this.byConversation.set(conversationId, m);
      if (this.byConversation.size > this.maxConversations) {
        const oldest = this.byConversation.keys().next().value;
        if (oldest !== undefined) this.byConversation.delete(oldest);
      }
    }
    const k = senderHex.toLowerCase();
    const prev = m.get(k);
    if (!prev || at >= prev.at) m.set(k, { at, ok });
  }

  /** True only when every listed person's latest message here said `openui:1`. */
  allCan(conversationId: string, humanHexes: readonly string[]): boolean {
    if (humanHexes.length === 0) return false;
    const m = this.byConversation.get(conversationId);
    if (!m) return false;
    return humanHexes.every((h) => m.get(h.toLowerCase())?.ok === true);
  }
}
