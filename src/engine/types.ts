/**
 * Public types of the embeddable engine.
 *
 * These are deliberately NOT the internal types (`HarnessChunk`,
 * `TurnInput`, `Config`): internals change in any PR, and an application
 * built on the engine must not break when they do. `events.ts` maps the
 * internal stream onto `EngineEvent`; everything else is translated at the
 * facade in `engine.ts`.
 */

import type { EngineErrorCode } from "./errors.ts";

// ─── engine ────────────────────────────────────────────────────────────────

export interface EngineOptions {
  /**
   * Absolute directory that holds EVERYTHING this engine owns: config,
   * personas (identity, vault, memory files), the memory database, the turn
   * registry. Created if missing. It is exclusive: one engine per root at a
   * time, across processes. Never point it at the host's own
   * `~/.config` / `~/.local/share` — the host daemon owns those.
   */
  root: string;
  /**
   * Where the engine's structured log lines go. Default `"stderr"` (JSON
   * lines, secrets redacted — the CLI's format). `"silent"` drops them. A
   * function receives each parsed record.
   */
  log?: "stderr" | "silent" | ((record: EngineLogRecord) => void);
}

export interface EngineLogRecord {
  ts: string;
  level: "debug" | "info" | "warn" | "error";
  msg: string;
  [field: string]: unknown;
}

export interface CreatePersonaOptions {
  /** One-line identity, e.g. "a support agent for Acme's billing API". */
  identity?: string;
  /** Default "professional". */
  tone?: "blunt" | "professional" | "casual" | "warm" | "playful";
  expertise?: string[];
  /** Who the persona serves, for its identity file. */
  owner?: string;
  /** Non-negotiable rules, one per line. */
  hardRules?: string;
  /**
   * How the persona carries itself, whatever the task — values, voice, how
   * it treats people, what it refuses. Written verbatim as SOUL.md: one
   * sentence, like `identity`, or a whole markdown document. Omitted:
   * phantombot's shared behaviour anchor. The other options above become
   * IDENTITY.md (who it is); the loader concatenates the two at every turn,
   * so both reach the system prompt.
   */
  soul?: string;
}

// ─── configuration ────────────────────────────────────────────────────────

/** Harness ids accepted in a chain; the engine validates against these. */
export type HarnessId = "native" | "pi-host" | "claude" | "codex";

export interface BrainConfig {
  /** Ordered fallback chain. Default `["native"]` (the embedded Pi engine). */
  chain?: HarnessId[];
  /** Model routing for the native engine. */
  native?: {
    /** Provider id Pi understands, e.g. "openrouter", "anthropic", "openai". */
    provider: string;
    /** Model that runs the turn. */
    model: string;
    /** Model swapped in for substantial code work. Equal to `model` disables the swap; "" clears it; omitted keeps the stored value. */
    coderModel?: string;
    /** Model used to look at images when `model` is not multimodal. "" clears it; omitted keeps it. */
    visionModel?: string;
    /**
     * Provider API key. Stored in the persona's ENCRYPTED vault, never in
     * config.toml. Omit to keep the key already stored — for the SAME
     * provider. Changing `provider` while a key is stored requires the new
     * provider's key in the same call; otherwise `configure` rejects with
     * `invalid_argument` and writes nothing, because the stored key belongs
     * to the previous provider and would be sent to the new one.
     */
    apiKey?: string;
  };
}

/**
 * The decision model: a fast classifier that answers typed questions with
 * calibrated probabilities (TypeSafe Jev is the model shipped today). It is a
 * general slot, not a vendor: any service implementing the decisions API can
 * fill it.
 */
export interface DecisionModelConfig {
  /**
   * `"openrouter"` (default) and `"typesafe"` are built-in transports with
   * known endpoints. Any other name is a custom vendor and REQUIRES `baseUrl`
   * — the engine never guesses where to send a credential. Changing the
   * provider resets `model`, `baseUrl` and `keyName` to the new provider's
   * defaults unless you pass them in the same call.
   *
   * `"phantomops"` (PhantomOps persona only): the server's decision model
   * over the brain's own token and endpoint; pass no `apiKey`, `baseUrl` or
   * `keyName`.
   */
  provider?: string;
  /** Model id. Default: the transport's default decision model. */
  model?: string;
  /** Decisions endpoint base URL. Required for a custom provider. */
  baseUrl?: string;
  /** Vault name the key is stored under. Default `PHANTOMBOT_JEV_API_KEY`. */
  keyName?: string;
  /** Stored in the persona's encrypted vault under `keyName`. Omit to keep the stored key. */
  apiKey?: string;
  /**
   * Let the decision model screen untrusted turns (the threat judge). When
   * off, screening uses the harness chain.
   */
  judge?: boolean | { threshold?: number; timeoutMs?: number };
  /** Let the decision model pick primary vs coder model per turn. */
  router?: boolean | { timeoutMs?: number };
}

/**
 * Semantic memory search. Without it memory search is field-weighted BM25
 * with link-graph expansion; with it, hybrid BM25 + vectors.
 */
export type EmbeddingsConfig =
  | { provider: "none" }
  | {
      /**
       * PhantomOps persona only: the server's embeddings model over the
       * brain's token and endpoint. Pass no `apiKey`, `baseUrl` or `model`.
       */
      provider: "phantomops";
      /** Vector width; omitted = measured with one embed at configure time. */
      dims?: number;
    }
  | {
      provider: "gemini";
      /** Stored in the persona's vault, never in config.toml. */
      apiKey: string;
      /** Default "gemini-embedding-001". */
      model?: string;
      /** Default 1536. */
      dims?: number;
    }
  | {
      /**
       * `"openai-compatible"` with your `baseUrl`, or a Pi provider id from
       * `embeddings.providers()` (its own endpoint; `baseUrl` is ignored,
       * saved as openai-compatible + that URL).
       */
      provider: string;
      /** http(s) endpoint of an OpenAI-compatible /embeddings server. */
      baseUrl?: string;
      model: string;
      /** Omit for an unauthenticated server; any stored key is then removed. */
      apiKey?: string;
      /** 0 or omitted: the server's native size. */
      dims?: number;
    };

/** Input of `engine.embeddings.check()`. */
/** One entry of `engine.embeddings.providers()`. */
export interface EmbeddingsProviderInfo {
  id: string;
  label: string;
  needsBaseUrl: boolean;
  /** True only for bring-your-own endpoints (a local server may need no key). */
  keyOptional: boolean;
  /** How a config stores this choice; absent for gemini and openai-compatible. */
  transport?: { provider: "openai-compatible"; baseUrl: string };
}

export interface EmbeddingsCheckInput {
  /** "gemini", "openai-compatible" or an id from `embeddings.providers()`. */
  provider: string;
  /** Gemini: required to check. OpenAI-compatible: optional (local servers). */
  apiKey?: string;
  /** OpenAI-compatible only: the `/v1` base URL. */
  baseUrl?: string;
  /** The model to prove with a live embed. Gemini default: "gemini-embedding-001". */
  model?: string;
}

/** Result of `engine.embeddings.check()`. */
export interface EmbeddingsCheck {
  /**
   * "verified": a live one-token embed with `model` succeeded. "failed": it
   * was refused or errored, save nothing. "unchecked": nothing to embed with
   * yet (no Gemini key, or no OpenAI-compatible model chosen).
   */
  status: "verified" | "failed" | "unchecked";
  /** Human-readable evidence. Never contains the key. */
  detail: string;
  /** Embedding model ids the provider offers; [] when the endpoint lists none. */
  models: string[];
  /** Vector size from the live embed; pass it as `embeddings.dims`. */
  dims?: number;
}

/** Result of `persona.memory.refresh()`. */
export interface MemoryRefreshResult {
  /** Files (re)indexed for keyword search. */
  indexed: number;
  /** Index rows removed for files that are gone. */
  removed: number;
  /** Chunks embedded by the configured embeddings provider (0 without one). */
  embedded: number;
  /** Chunks the provider failed to embed; retried on the next refresh. */
  embedFailed: number;
  /** Set when the refresh could not complete. Never throws for this. */
  error?: string;
}

export interface VoiceDirectionSettings {
  enabled: boolean;
  /**
   * `"elevenlabs"`, `"openai-compatible"` (with `baseUrl`), or a Pi provider
   * id from `voiceModels.providers()`, saved as openai-compatible + its URL.
   * `"phantomops"` (PhantomOps persona only): the server's model over the
   * brain's own token and endpoint; pass no `apiKey`, `baseUrl` or `keyEnv`.
   */
  provider?: string;
  baseUrl?: string;
  keyEnv?: string;
  model?: string;
  voice?: string;
  speed?: number;
  /** Omit to retain the persona-vault key. */
  apiKey?: string;
}
export interface VoiceSettings {
  tts?: VoiceDirectionSettings;
  stt?: VoiceDirectionSettings;
}

export interface PersonaConfig {
  voice?: VoiceSettings;
  brain?: BrainConfig;
  decisionModel?: DecisionModelConfig;
  embeddings?: EmbeddingsConfig;
}

// ─── phantomchat channel ──────────────────────────────────────────────────

/** A persona's PhantomChat identity and allowlist (`persona.phantomchat.info()`). */
export interface PhantomchatInfo {
  /** The persona's npub, or null when it has no Nostr identity yet. */
  npub: string | null;
  /** The persona has a phantomchat.json (an allowlist has been set). */
  configured: boolean;
  /** npubs answered as the principal. */
  allowedNpubs: string[];
}

export interface PhantomchatStartOptions {
  /** Relays to use instead of the persona's cached list. wss:// or ws:// URLs. */
  relays?: string[];
  /** Name published in the persona's profile. Default: the persona name, capitalised. */
  displayName?: string;
}

/** Where a persona's hosted PhantomChat channel is. */
/**
 * What an allowlist change did to the channel (`allow`/`disallow`). The change
 * itself is on disk either way; `restart` says whether the listener took it.
 *   - "none":      no restart was needed — nothing changed, or the channel is
 *                  stopped and reads the list when started.
 *   - "restarted": the running channel was restarted and is up again.
 *   - "failed":    the restart failed; the channel is stopped (status
 *                  "failed", same `error`). The app should show
 *                  "restart needed" and call `start()` again.
 */
export type PhantomchatRestart = "none" | "restarted" | "failed";

export interface PhantomchatAllowResult {
  npub: string;
  /** False when `npub` was already allowed (nothing written, no restart). */
  added: boolean;
  restart: PhantomchatRestart;
  /** Why the restart failed (restart "failed"). */
  error?: string;
}

export interface PhantomchatDisallowResult {
  /** False when `npub` was not on the list (nothing written, no restart). */
  removed: boolean;
  restart: PhantomchatRestart;
  error?: string;
}

export interface PhantomchatStatus {
  state: "stopped" | "starting" | "running" | "failed";
  /** Set once the channel has an identity. */
  npub?: string;
  /** Relays in use while running. */
  relays?: number;
  /** Why it failed (state "failed"). */
  error?: string;
}

// ─── harnesses ─────────────────────────────────────────────────────────────

/**
 * One brain the engine can run (`engine.harnesses.detect()`). Persist a choice
 * with `persona.configure({ brain: { chain: [id] } })`.
 */
export interface HarnessInfo {
  /** Chain id: "native", "claude", "codex" or "pi-host". */
  id: "native" | "claude" | "codex" | "pi-host";
  /** Display name, e.g. "Claude Code". */
  label: string;
  /** The pi engine inside phantombot: always present, needs a provider key. */
  builtIn: boolean;
  /** The harness's CLI was found on this machine (always true for native). */
  found: boolean;
  /** Resolved executable, when found (host harnesses only). */
  path?: string;
  /** First line of `<cli> --version`, when it answered. */
  version?: string;
  /**
   * The command the user runs to sign the CLI in (host harnesses only).
   * Sign-in is the CLI's own; detection does not check it.
   */
  loginHint?: string;
}

// ─── providers ─────────────────────────────────────────────────────────────

/** One provider the native engine can run (`engine.providers.list()`). */
export interface ProviderInfo {
  /** Id to pass as `brain.native.provider`, e.g. "openrouter". */
  id: string;
  /** Display name, e.g. "OpenRouter". */
  label: string;
  /** The user must supply a base URL (a self-hosted OpenAI-compatible server). */
  needsBaseUrl: boolean;
  /** An empty key is a valid configuration (an unauthenticated local server). */
  keyOptional: boolean;
  /**
   * `check` can give this provider a verdict. When false it always answers
   * "unverified": show "cannot verify this provider", not "verification failed".
   */
  checkable: boolean;
  /**
   * The provider routes models itself (PhantomOps `phantomops/auto`): show no
   * model picker and use `defaultModel`.
   */
  autoModel: boolean;
  /** The model almost everyone wants, when the provider has one. */
  defaultModel?: string;
  /** Prompt copy for the credential field, when the provider has its own. */
  keyLabel?: string;
}

export interface ProviderCheckOptions {
  /**
   * Endpoint for a bring-your-own provider: required where `needsBaseUrl`,
   * an override for PhantomOps. Must start with http:// or https://. Any other
   * provider rejects it with `invalid_argument`.
   */
  baseUrl?: string;
}

/** One model from the provider's own catalogue. */
export interface ProviderModel {
  /** Id to pass as `brain.native.model`. */
  id: string;
  /** The provider says it accepts image input. */
  supportsImages: boolean;
}

/** Result of `engine.providers.check()`. */
export interface ProviderCheck {
  /**
   * "verified": the provider accepted the key. "invalid": it explicitly
   * rejected it (401/403), the only verdict to block on. "unverified": it
   * could not be checked (no known endpoint, network error, outage).
   */
  status: "verified" | "invalid" | "unverified";
  /** Human-readable evidence (HTTP status or error text). Never contains the key. */
  detail: string;
  /**
   * Models this account can use. The provider's live list; Pi's bundled list
   * for that provider when the live list cannot be read (no list endpoint, an
   * unverifiable key, an outage). [] when the key was rejected, when no key was
   * supplied for a provider that needs one, and for a bring-your-own endpoint
   * whose list could not be read.
   */
  models: ProviderModel[];
}

/** Result of `persona.brain()`. */
export interface NativeBrainInfo {
  /** Absent when the persona has no native routing configured. */
  provider?: string;
  model?: string;
  /** The stored endpoint (`[harnesses.pi.routing].base_url`), for bring-your-own-endpoint providers only. */
  baseUrl?: string;
  /** A provider key is stored in the vault (the key itself is never returned). */
  hasKey: boolean;
}

/**
 * Result of `persona.platformModels()`: the models a PhantomOps persona
 * inherits from its server. A missing field = the server has none configured
 * for that slot; configure the slot only when it is present.
 */
export interface PlatformModels {
  /**
   * "available": the server answered (fields below are what it has).
   * "unavailable": not a PhantomOps persona, no stored token, the token was
   * rejected or the server could not be reached; `detail` says which.
   */
  status: "available" | "unavailable";
  /** Human-readable reason when unavailable. Never contains the token. */
  detail: string;
  /** The platform embeddings model id. */
  embeddings?: string;
  /**
   * The platform embeddings vector width, from one live embed. Absent when
   * the probe failed; `configure` then probes again (or takes `dims`).
   */
  embeddingsDims?: number;
  /** The platform decision model id (the server's decision switch is on). */
  decision?: string;
  /** The platform text-to-speech model and the Voice IDs it offers. */
  tts?: { model: string; voices: string[] };
  /** The platform speech-to-text model id. */
  stt?: string;
}

// ─── decision models ───────────────────────────────────────────────────────

/** A built-in decision-model transport `engine.decisionModels.check()` can verify. */
export type DecisionModelProvider = "openrouter" | "typesafe";

/** One entry of `engine.decisionModels.providers()`. */
export interface DecisionModelProviderInfo {
  id: DecisionModelProvider;
  label: string;
  /** The model to preselect, when the provider has a recommended one. */
  defaultModel?: string;
}

/** Result of `engine.decisionModels.check()`. */
export interface DecisionModelCheck {
  /**
   * "verified": the provider accepted the key. "invalid": it explicitly
   * rejected it (401/403), the only verdict to block on. "unverified": it
   * could not be checked (no key, network error, outage).
   */
  status: "verified" | "invalid" | "unverified";
  /** Human-readable evidence (HTTP status or error text). Never contains the key. */
  detail: string;
  /**
   * Decision model ids to pass as `decisionModel.model`, the default
   * (`typesafe/jev-1.13`) first; [] when the key was rejected or not given.
   */
  models: string[];
}

// ─── turns ─────────────────────────────────────────────────────────────────

/**
 * Who authored the message. REQUIRED, with no default, because it is the
 * security boundary:
 *   - "untrusted": anything a third party can influence (your app's end
 *     users, email, web content, webhooks). Screened by the threat judge
 *     before a capable harness sees it; a suspicious message is HELD. The
 *     judge runs tool-less on `native`, `pi-host` or `claude` — never on
 *     `codex` — so a chain with none of those cannot take untrusted input
 *     and the turn fails with `not_configured`, whatever `tools` it asked
 *     for and whether or not a decision model judge is enabled.
 *   - "principal": the persona's owner speaking, from code you control.
 *     Not screened. Never pass end-user input as "principal".
 */
export type MessageSource = "untrusted" | "principal";

/**
 * Tool surface for the turn. Default `"none"`: the model can think and
 * answer but cannot run commands, edit files or call MCP servers. A harness
 * that can only reach read-only rather than tool-less (`codex`) is left out
 * of a `"none"` turn's chain, and out of the threat screen's chain on every
 * turn; a chain with nothing else fails with `not_configured`. `"full"` is
 * the persona's complete surface, MCP servers
 * registered under the root included — only with input you trust and a
 * `workingDir` you are willing to let it change. `{ allow }` is a positive
 * grant that only claude honours (defence in depth, not a boundary).
 */
export type ToolsPolicy = "none" | "full" | { allow: string[] };

export interface TurnOptions {
  message: string;
  source: MessageSource;
  /**
   * Conversation key, e.g. `user:42`. Namespaced by the engine as
   * `app:<key>` so it can never collide with a chat channel's history.
   * When set, history is loaded and saved (and memory retrieval runs)
   * unless `history: false`. Omitted = a stateless one-off turn.
   */
  conversation?: string;
  history?: boolean;
  tools?: ToolsPolicy;
  /** Harness cwd. Default: the persona's own directory. */
  workingDir?: string;
  /** Appended to the system prompt for this turn only. */
  instructions?: string;
  signal?: AbortSignal;
}

export type EngineEvent =
  /** A delta of the reply text, in order. */
  | { type: "text"; text: string }
  /** A tool call started or progressed (only when tools are enabled). */
  | {
      type: "tool";
      title: string;
      kind?: string;
      locations?: string[];
    }
  /** A human-readable progress/status note (fallback, resume, ...). */
  | { type: "status"; note: string }
  /** The untrusted message was held by the threat screen. Terminal. */
  | { type: "held"; message: string }
  /** The turn completed. Terminal. */
  | { type: "done"; text: string; held: boolean }
  /** The turn failed. Terminal. */
  | { type: "error"; code: EngineErrorCode; message: string };

export interface TurnResult {
  /** Final reply text (the hold notice when `held`). */
  text: string;
  /** True when the threat screen held an untrusted message. */
  held: boolean;
  /** The namespaced conversation key the turn ran under. */
  conversation: string;
}

export interface TurnStream extends AsyncIterable<EngineEvent> {
  /** Resolves with the final result, or rejects with an EngineError. */
  result(): Promise<TurnResult>;
  /** Abort the turn; its harness process group is killed. */
  cancel(): void;
}

// ─── structured output ─────────────────────────────────────────────────────

/**
 * Standard Schema v1 (https://standardschema.dev) — implemented by Zod
 * (3.24+), Valibot, ArkType and others. Declared here so the engine carries
 * no schema-library dependency.
 */
export interface StandardSchemaV1<Output = unknown> {
  readonly "~standard": {
    readonly version: 1;
    readonly vendor: string;
    readonly validate: (
      value: unknown,
    ) => StandardSchemaResult<Output> | Promise<StandardSchemaResult<Output>>;
  };
}

export type StandardSchemaResult<Output> =
  | { readonly value: Output; readonly issues?: undefined }
  | {
      readonly issues: ReadonlyArray<{
        readonly message: string;
        readonly path?: ReadonlyArray<PropertyKey | { readonly key: PropertyKey }>;
      }>;
    };

/** A validator: a Standard Schema, or a function that returns the value or throws. */
export type OutputValidator<T> = StandardSchemaV1<T> | ((value: unknown) => T);

export interface StructuredTurnOptions<T> extends Omit<TurnOptions, "message"> {
  message: string;
  /** Validates (and may transform) the parsed JSON. */
  schema: OutputValidator<T>;
  /**
   * JSON Schema shown to the model so it knows the shape to produce.
   * Strongly recommended; the validator alone is not visible to the model.
   */
  jsonSchema?: Record<string, unknown>;
  /**
   * Extra attempts after an invalid answer, each told what was wrong.
   * Default 1 when `tools` is "none", 0 otherwise — a retry re-runs the
   * whole turn, and a turn with tools may already have had side effects.
   */
  retries?: number;
}

export interface StructuredResult<T> extends TurnResult {
  value: T;
  /** Attempts used (1 = first answer was valid). */
  attempts: number;
}

// ─── decisions ─────────────────────────────────────────────────────────────

export type DecisionQuestion =
  /** Pick one of the keys; each value describes when to pick it. At most 255. */
  | { type: "choice"; instructions: string; criteria: Record<string, string> }
  /** Ordinal scale, lowest level first. At most 10 levels. */
  | { type: "score"; instructions: string; criteria: string[] };

export interface DecideOptions {
  /** The frame: what is being decided and how. */
  instructions: string;
  /** The content the decision is about. */
  state: string;
  /** Typed questions keyed by an id you choose. */
  questions: Record<string, DecisionQuestion>;
  /** Hard cap. Default 5000 ms. */
  timeoutMs?: number;
  signal?: AbortSignal;
}

export type DecisionAnswer =
  | {
      type: "choice";
      choice: string;
      probabilities: Record<string, number>;
      confidence: number;
    }
  | {
      type: "score";
      /** Expected level, 0 .. levels-1 (float). */
      score: number;
      probabilities: Record<string, number>;
      confidence: number;
    };

export interface DecisionResult {
  answers: Record<string, DecisionAnswer>;
  latencyMs: number;
}

// ─── memory ────────────────────────────────────────────────────────────────

export interface MemoryHit {
  /** Persona-relative path of the note, e.g. `memory/2026-09-22.md`. */
  path: string;
  scope: "memory" | "kb" | "turns";
  /** Lexical (BM25F) score, when the text matched. */
  ftsScore?: number;
  /** Cosine similarity, when embeddings are configured and matched. */
  vecScore?: number;
  /** Fused rank score (hybrid search). */
  rrfScore?: number;
  /** Pulled in by link-graph expansion rather than matching directly. */
  expanded?: boolean;
  snippet?: string;
}

export interface MemorySearchOptions {
  limit?: number;
  scope?: "memory" | "kb" | "turns" | "all";
}

/** Bounded workflows shared by desktop and standalone runtimes. */
export type { SecurityPolicy, NetworkGrant, BrokerOperation, SecurityAudit } from "./securityTypes.ts";
