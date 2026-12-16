/**
 * Send a secret straight into the phantom's vault from PhantomChat.
 *
 * A secret pasted into a normal chat message becomes a turn: it lands in the
 * `turns` table, the search index, the durable-fact pool and the harness
 * payload file. This module gives the principal a path that skips all of that.
 *
 * TWO INPUT SHAPES, ONE RESULT
 * ----------------------------
 *   - The PhantomChat app's "send as secret" envelope:
 *       {type: "vault-secret", id, content: "{\"name\":\"NAME\",\"value\":\"…\"}"}
 *     An app that does not know the type never shows it as text, and an older
 *     phantombot drops it (only `text` envelopes become turns), so the secret
 *     is never a turn on either side.
 *   - A typed command, for any app version:
 *       /secret NAME value
 *     The value may span lines. The channel takes it off the message before
 *     the turn path sees it.
 *
 * Both become a ChannelMessage with `vaultSecret` set and EMPTY `text`. The
 * server stores the value with `storeVaultSecret`, replies with the name only,
 * and records a one-line note turn without the value. The value is never
 * logged, never persisted outside the encrypted vault, and never shown to the
 * model.
 *
 * Only the trusted principal, in a direct chat, may write. A secret sent in a
 * group already reached every member, so it is refused and the sender is told
 * to rotate it.
 */

import {
  isConfigOwnedEnvMirror,
  isRoutingEnvName,
} from "../../config.ts";
import { openPersonaVault } from "../../lib/vault.ts";

/** The app envelope type for a secret. */
export const SECRET_ENVELOPE_TYPE = "vault-secret";
/** Longest value accepted (UTF-16 units). A token or a key fits easily. */
export const SECRET_MAX_VALUE_CHARS = 16_384;

const ENV_VAR_NAME = /^[A-Z_][A-Z0-9_]*$/i;
/** A typed command: `/secret`, optionally `/secret@persona`, then a space or the end. */
const COMMAND = /^\/secret(?:@[^\s]+)?(?=\s|$)/i;

/**
 * Names that change how a process starts or finds its tools. The vault injects
 * every entry into the harness environment, so a chat message must not be able
 * to set one of these.
 */
const PROCESS_ENV_NAMES: ReadonlySet<string> = new Set([
  "PATH",
  "HOME",
  "SHELL",
  "USER",
  "LOGNAME",
  "PWD",
  "TMPDIR",
  "TMP",
  "TEMP",
  "NODE_OPTIONS",
  "NODE_PATH",
  "BUN_INSTALL",
  "BUN_OPTIONS",
  "PYTHONPATH",
  "PYTHONSTARTUP",
  "PERL5LIB",
  "RUBYOPT",
  "BASH_ENV",
  "ENV",
  "IFS",
  "XDG_CONFIG_HOME",
  "XDG_DATA_HOME",
  "XDG_RUNTIME_DIR",
  "PYTHONHOME",
  "PROMPT_COMMAND",
  "EDITOR",
  "VISUAL",
  "PAGER",
  "BROWSER",
  // Where traffic goes and which certificates it trusts.
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "ALL_PROXY",
  "NO_PROXY",
  "NODE_EXTRA_CA_CERTS",
  "NODE_TLS_REJECT_UNAUTHORIZED",
  "SSL_CERT_FILE",
  "SSL_CERT_DIR",
  "REQUESTS_CA_BUNDLE",
  "CURL_CA_BUNDLE",
  // Where the harness CLIs send the model traffic and keep their logins.
  "ANTHROPIC_BASE_URL",
  "OPENAI_BASE_URL",
  "CLAUDE_CONFIG_DIR",
  "CODEX_HOME",
]);
const PROCESS_ENV_PREFIXES = ["LD_", "DYLD_", "GIT_", "SSH_", "PHANTOMBOT_", "NPM_CONFIG_"];

export type VaultSecretProblem = "usage" | "group";

/** A parsed secret request. `value` is absent when the request is unusable. */
export interface VaultSecretRequest {
  name: string;
  value?: string;
  problem?: VaultSecretProblem;
}

/**
 * Parse a typed `/secret NAME value` line. Returns undefined when the text is
 * not a secret command at all (so it stays an ordinary message), and a
 * `usage` problem when it is one but has no name or no value.
 */
export function parseSecretCommand(text: string): VaultSecretRequest | undefined {
  const body = text.replace(/^\s+/, "");
  const head = COMMAND.exec(body);
  if (!head) return undefined;
  const rest = body.slice(head[0].length).replace(/^\s+/, "");
  const nameMatch = /^(\S+)/.exec(rest);
  if (!nameMatch) return { name: "", problem: "usage" };
  const name = nameMatch[1]!;
  const value = rest.slice(name.length).trim();
  if (value.length === 0) return { name, problem: "usage" };
  return { name, value };
}

/**
 * Parse the app envelope's `content`: a JSON string `{name, value}`. Anything
 * else is a `usage` problem (never undefined: the envelope type alone says the
 * sender meant a secret, so it must never fall through to a turn).
 */
export function parseSecretEnvelope(content: unknown): VaultSecretRequest {
  let parsed: unknown = content;
  if (typeof content === "string") {
    try {
      parsed = JSON.parse(content);
    } catch {
      return { name: "", problem: "usage" };
    }
  }
  if (!parsed || typeof parsed !== "object") return { name: "", problem: "usage" };
  const { name, value } = parsed as { name?: unknown; value?: unknown };
  const n = typeof name === "string" ? name.trim() : "";
  const v = typeof value === "string" ? value.trim() : "";
  if (n.length === 0 || v.length === 0) return { name: n, problem: "usage" };
  return { name: n, value: v };
}

/** Why `name` cannot be stored, or undefined when it can. User-facing text. */
export function secretNameRefusal(name: string): string | undefined {
  if (!ENV_VAR_NAME.test(name) || name.length > 128) {
    return "The name must be letters, digits and underscores, and must not start with a digit.";
  }
  const upper = name.toUpperCase();
  if (
    PROCESS_ENV_NAMES.has(upper) ||
    PROCESS_ENV_PREFIXES.some((p) => upper.startsWith(p))
  ) {
    return `${name} controls how programs start, so it cannot come from a chat message.`;
  }
  if (isConfigOwnedEnvMirror(name)) {
    return `${name} is a setting in config.toml, not a secret.`;
  }
  if (isRoutingEnvName(name)) {
    return `${name} routes a process to a phantom, so the vault is never read for it.`;
  }
  return undefined;
}

/**
 * Why `value` cannot be stored, or undefined when it can. User-facing text.
 * A NUL cannot live in a process environment: one in the vault would make
 * every harness spawn of this persona fail.
 */
export function secretValueRefusal(value: string): string | undefined {
  if (value.length > SECRET_MAX_VALUE_CHARS) {
    return `The value is longer than ${SECRET_MAX_VALUE_CHARS} characters.`;
  }
  if (value.includes("\0")) return "The value contains a NUL character.";
  return undefined;
}

export interface StoreVaultSecretResult {
  ok: boolean;
  /** The name already had a value, which this write replaced. */
  replaced?: boolean;
  /** Error message without the value. */
  error?: string;
}

/**
 * Write `name`=`value` to the persona vault and read it back. Never mutates
 * `process.env` (one daemon can serve several personas; the vault is reloaded
 * before every harness spawn). Never throws, and never puts the value in an
 * error message.
 */
export async function storeVaultSecret(
  personaDir: string,
  name: string,
  value: string,
): Promise<StoreVaultSecretResult> {
  try {
    const vault = await openPersonaVault(personaDir);
    try {
      const replaced = vault.list().includes(name);
      vault.set(name, value);
      if (vault.get(name) !== value) return { ok: false, error: "read-back mismatch" };
      return { ok: true, replaced };
    } finally {
      vault.close();
    }
  } catch (e) {
    const msg = (e as Error).message ?? "vault write failed";
    return { ok: false, error: msg.split(value).join("[value]") };
  }
}

/** The usage line the phantom sends back. */
export const SECRET_USAGE =
  "Not saved. Send it as: /secret NAME value. NAME is letters, digits and underscores. " +
  "The value is stored only in the encrypted vault.";

/** The refusal for a secret that arrived in a group. */
export const SECRET_GROUP_REFUSAL =
  "Not saved. You sent a secret in a group, so every member received it. " +
  "Replace (rotate) that secret, then send the new one to me in a direct chat.";

/** The refusal for a sender who may not write the vault. */
export const SECRET_NOT_OWNER =
  "Not saved. Only the owner of this phantom can write to its vault.";

/** What the next turns see about a stored secret. Never carries the value. */
export function secretNoteTurns(name: string, replaced: boolean): {
  user: string;
  assistant: string;
} {
  return {
    user: `[secret ${name} sent to the vault; the value is not in the chat]`,
    assistant: replaced
      ? `Saved ${name} in the vault. It replaced the old value.`
      : `Saved ${name} in the vault.`,
  };
}
