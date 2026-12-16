# Embedding the engine (`phantombot/engine`)

Phantombot's engine can be imported as a TypeScript library. An application
gets the same machinery the daemon runs: personas, memory and retrieval, the
threat screen, and the harness chain with fallback and watchdogs. The decision
model slot is included too. You do not run a daemon, a Telegram bot or a CLI
subprocess to get it.

```ts
import { createEngine } from "phantombot/engine";

const engine = await createEngine({ root: "/srv/myapp/phantom" });
const aria = (await engine.personas.exists("aria"))
  ? engine.persona("aria")
  : await engine.personas.create("aria", { identity: "the support assistant for Acme" });

await aria.configure({
  brain: {
    native: { provider: "openrouter", model: "z-ai/glm-5.3-flash", apiKey: process.env.OPENROUTER_API_KEY },
  },
  decisionModel: { provider: "openrouter", apiKey: process.env.OPENROUTER_API_KEY, judge: true },
});

for await (const ev of aria.turn({ source: "untrusted", conversation: "user-42", message: userText })) {
  if (ev.type === "text") process.stdout.write(ev.text);
  if (ev.type === "held") console.log("held for review:", ev.message);
}

await engine.close();
```

## Requirements

- **Bun.** The engine uses `bun:sqlite` and `Bun.spawn`, like the CLI. Node and
  Deno are not supported yet.
- **A harness.** The default `native` harness is the Pi engine that phantombot
  embeds, so it needs only a provider and an API key. `pi-host`, `claude` and
  `codex` use the host's installed CLIs, exactly as the daemon does.

## Installing

Depend on a release tag. Every merge to `main` is tagged `v1.1.<N>` (see the
README's release rings). A tag is a promoted, stable release only once it
appears on the stable ring.

```bash
bun add github:phantomyard/phantombot#v1.1.<N>
```

```json
{ "dependencies": { "phantombot": "github:phantomyard/phantombot#v1.1.<N>" } }
```

- **No build step.** The package ships its TypeScript sources and the public
  declarations committed in `types/engine/`. `phantombot/engine` resolves
  `types` there, so your typecheck sees only the public API, never
  phantombot's internals.
- **Hoisted installs work.** Bun places phantombot's dependencies next to it,
  pi included. The embedded engine finds pi through its package root, not a
  fixed `node_modules` path.
- **Two blocked install scripts are expected.** Bun reports them after
  install. `@google/genai`'s preinstall is a no-op and `protobufjs`'s
  postinstall is a version notice. The engine needs neither, so leave them
  untrusted.

For development against a local checkout:

```bash
cd phantombot && bun install && bun link
cd ../your-app && bun link phantombot
```

After changing anything under `src/engine/`, run `bun run build:engine-types`
and commit `types/engine/`. The test suite fails while the committed
declarations are stale.

## The root

`root` must be an absolute directory. It holds everything the engine owns:

| Path | Contents |
|---|---|
| `<root>/config/phantombot/config.toml` | root-wide settings (optional) |
| `<root>/data/phantombot/personas/<name>/` | persona files, `config.toml`, encrypted `vault.sqlite`, journal, KB |
| `<root>/data/phantombot/memory.sqlite` | turns, durable facts, drawers |
| `<root>/state/phantombot/` | engine lock, turn registry, digests |

- **It is exclusive.** A second engine on the same root, in this process or
  any other, fails with `root_locked` until the first one closes. Two writers
  on one memory database is how memory gets corrupted.
- **It is isolated from the host.** The engine never reads the host's
  `~/.config/phantombot` or `~/.local/share/phantombot`. It also ignores the
  host's location variables (`PHANTOMBOT_CONFIG`, `PHANTOMBOT_PERSONAS_DIR`,
  `PHANTOMBOT_MEMORY_DB`, `PHANTOMBOT_STATE`, …). Tuning variables such as
  timeouts still apply. Never point `root` at the host's own directories: the
  host daemon owns those.
- **Harness subprocesses inherit it.** They receive the root as `XDG_*`
  variables plus the marker `PHANTOMBOT_ENGINE_SCOPE=1`. A tool the model runs
  that calls `phantombot memory search` therefore reads the same memory, and a
  `phantombot` CLI started under the marker skips the host-only bootstrap: it
  never imports the host's legacy plaintext `~/.env` into the root's vaults.
- **Its directories are owner-only.** `config/`, `data/` and `state/` are
  created `0700` (masked by your umask), because the tree holds the encrypted
  vaults and the memory database.

## Trust: `source` is required

Every turn states who wrote the message. There is no default, because this is
the security boundary.

| `source` | Meaning | Screening |
|---|---|---|
| `"untrusted"` | Anything a third party can influence: your end users, email, web pages, webhooks | The threat judge scores it before any capable harness runs. At or above the threshold the turn is **held**: nothing runs, you get a `held` event, and the owner is notified on any channel the persona has. |
| `"principal"` | The persona's owner, speaking through code you control | Not screened |

Never pass end-user input as `"principal"`.

The judge is a tool-less turn, and it runs only on a harness that is genuinely
tool-less: `native`, `pi-host` or `claude`, never `codex` (see below). A chain
with none of those cannot screen, so an untrusted turn on it fails with
`not_configured` before the text reaches any harness, whatever `tools` the
turn asked for. `"principal"` turns on such a chain are unaffected.

With `decisionModel.judge` enabled, the persona's decision model screens
untrusted input first. If it is unavailable, screening falls back to the
harness judge. If that produces no verdict either, the turn is held: a
`held` event, never a reply. The tool-less harness is therefore required
either way: without it a decision-model outage would leave nothing to screen
with, and every untrusted turn would be held.

## Tools: `"none"` by default

`tools` sets what the model can do during a turn:

- **`"none"`** (default). It thinks and answers, and cannot run commands, edit
  files or call MCP servers. `native`, `pi-host` and `claude` run genuinely
  tool-less. Codex only reaches read-only (`--sandbox read-only`, a shell that
  can still read files), so it is left out of a `"none"` turn's chain; a chain
  with nothing else fails with `not_configured`. The threat screen's judge is
  a tool-less turn spawned in the persona directory and handed the untrusted
  text, so it is held to the same rule and never runs on codex either.
- **`"full"`**. The persona's whole surface, including any MCP servers
  registered under the root (`phantombot mcp` run with the root's `XDG_*`
  variables). Use it only with input you trust and a `workingDir` you are
  willing to let it change.
- **`{ allow: [...] }`**. A positive grant of built-in tools; MCP stays on.
  Claude honours it. Pi and Codex ignore it, so it is defence in depth, not a
  boundary.

`workingDir` defaults to the persona's own directory, never `$HOME`.

## API

### `createEngine({ root, log? })`

Opens the engine. `log` is one of:

- `"stderr"` (default): JSON lines with secrets redacted, like the CLI.
- `"silent"`: drop them.
- A function that receives each parsed record.

The option also captures lines logged from abort listeners and subprocess
bookkeeping.

`engine.close()` cancels in-flight turns, waits for their harness process
groups to die, closes the database and releases the root. It is idempotent.
`await using engine = await createEngine(...)` works too.

### Personas

```ts
await engine.personas.list();                    // string[]
await engine.personas.exists("aria");            // boolean
await engine.personas.create("aria", { identity, tone, expertise, owner, hardRules, soul });
await engine.personas.delete("aria");            // true if it existed
const aria = engine.persona("aria");             // cheap handle; existence checked on use
```

`delete` stops the persona's PhantomChat channel, cancels its running turns and
waits for them to unwind, then removes its memory rows (scheduled tasks
included), search index and directory (vault and identity included). A turn
started on a deleted persona ends with `persona_not_found`. Other personas are
untouched.

Everything keyed by the deleted NAME goes too, so nothing is left pointing at a
persona that no longer exists: if it was the host default, `default_persona` is
re-pointed at the same survivor a broken default would heal to (or cleared when
it was the last one), through the audited `state.json` writer; its native agent
dir `pi-native/personas/<name>` (the `auth.json` and model config the embedded
engine would otherwise inherit into a persona re-created under that name) is
removed — the host-level `pi-native/agent` migration source is not — and its
`autostart_personas` / `[autostart_modes]` roster entries are dropped.

The TUI's own removal (`phantombot` → a phantom → remove) is the other door to
the same state, and it prunes the same name-keyed debris. It ARCHIVES the
persona directory rather than deleting it (`personas-archive/<name>-<stamp>/`,
restorable with `persona --import`), but the native agent dir is not persona
content: it is per-host engine state keyed by the name, so it is removed there
too. A restored persona provisions its own credential on its first native turn
instead of inheriting the archived one.

A persona is two files the loader concatenates at every turn. `identity`,
`tone`, `expertise`, `owner` and `hardRules` become **IDENTITY.md** (who it
is). `soul` is how it carries itself (values, voice, what it refuses), written
verbatim as **SOUL.md**: a sentence like `identity`, or a whole markdown
document, whichever you have. Omitted, the persona gets phantombot's shared
behaviour anchor. An empty `soul` is rejected with `invalid_argument`.

```ts
await engine.personas.create("aria", {
  identity: "the support assistant for Acme",
  soul: "Patient and precise. Never guesses a refund amount.",
});
```

### Providers: `engine.providers`

For an app's own setup screen: list the providers the native engine can run,
check a key, and read the models that account can use. Nothing is stored; save
the choice with `persona.configure`.

```ts
const providers = await engine.providers.list();
// [{ id: "openrouter", label: "OpenRouter", needsBaseUrl: false, keyOptional: false,
//    checkable: true, autoModel: false }, ...]

const check = await engine.providers.check("openrouter", typedKey);
// { status: "verified" | "invalid" | "unverified", detail, models: [{ id, supportsImages }] }
if (check.status !== "invalid") {
  await aria.configure({ brain: { native: { provider: "openrouter", model: picked, apiKey: typedKey } } });
}
```

- `status` is `"invalid"` only when the provider explicitly rejected the key
  (401/403); block on that alone. `"unverified"` means it could not be checked
  (no known endpoint, network error, outage).
- `checkable: false` means `check` has no endpoint for that provider and will
  always answer `"unverified"`; say "cannot verify", not "failed".
- `models` is the provider's live list. When the live list cannot be read (no
  list endpoint, an unverifiable key, an outage) it is Pi's bundled model list
  for that provider instead. It is `[]` when the key was rejected, when no key
  was given where one is required, and for bring-your-own endpoints
  (`needsBaseUrl`) whose list could not be read. Fall back to free-text model
  entry when it is empty.
- `autoModel: true` (PhantomOps) means show no model picker and use
  `defaultModel`. `keyLabel`, when present, is the prompt copy for the key field.
- Providers with `needsBaseUrl` (a self-hosted OpenAI-compatible server) need
  `{ baseUrl }`; for those `keyOptional` means an empty key is valid. A
  `baseUrl` must start with `http://` or `https://`, is an override only for
  PhantomOps, and is rejected with `invalid_argument` for any other provider.
- **`check` is caller-directed egress:** it makes the host issue
  `GET {baseUrl}/models` and reports a verdict from the status code or
  transport error, so it reveals whether any address the machine can route to
  answers. Intended for a local setup screen; do not expose it to a renderer
  you do not trust.
- `detail` never contains the key.

### Harnesses: `engine.harnesses`

For an app's own brain picker: which harnesses this machine can run.

```ts
const harnesses = await engine.harnesses.detect();
// [{ id: "native", label: "Built-in (native)", builtIn: true, found: true, version: "pi 1.10.0" },
//  { id: "claude", label: "Claude Code", builtIn: false, found: true,
//    path: "/home/me/.local/bin/claude", version: "2.1.0 (Claude Code)", loginHint: "claude auth login" },
//  { id: "codex", label: "Codex", builtIn: false, found: false, loginHint: "codex login" },
//  { id: "pi-host", label: "Pi", builtIn: false, found: false, loginHint: "pi" }]
await persona.configure({ brain: { chain: ["claude", "native"] } });
```

- It uses the same detector as `phantombot harness`, `doctor` and the
  daemon: `PATH`, then the install locations `PATH` often misses
  (`~/.local/bin`, `~/.bun/bin`, nvm/fnm, `%APPDATA%\npm`, and on macOS
  `/opt/homebrew/bin` and `/usr/local/bin`, because an app started from the
  Dock does not get the shell's `PATH`). A harness it reports as found is one
  a turn will find.
- `version` is the first line of `<cli> --version`. That runs no inference.
  It is absent when the CLI did not answer, or for a Windows `.cmd` shim.
- It does not check sign-in. A host harness uses its own CLI's login (see
  `loginHint`). An app should say "signed in through the CLI" rather than
  ask for a key.
- A host harness picks its own model, so there is no model list.
- Keep `native` (or `pi-host`/`claude`) in a codex chain. Codex cannot run
  tool-less (see "Tools" above), so on its own it cannot screen untrusted
  input.
- It stores nothing.

### Decision models: `engine.decisionModels`

For an app's own decision-model setup screen: check a key for a built-in
transport (`"openrouter"` or `"typesafe"`) and read its decision models, the
same list the `phantombot decision-model` wizard offers. Nothing is stored;
save the choice with `persona.configure`.

```ts
const check = await engine.decisionModels.check("openrouter", typedKey);
// { status: "verified" | "invalid" | "unverified", detail, models: ["typesafe/jev-1.13", ...] }
if (check.status !== "invalid") {
  await aria.configure({ decisionModel: { provider: "openrouter", model: picked, apiKey: typedKey } });
}
```

- `status` means what it means for `providers.check`: `"invalid"` only when
  the provider explicitly rejected the key (401/403). OpenRouter is checked at
  `/api/v1/key` (its model catalogue is public); TypeSafe at `/v1/models`.
- `models` starts with the default (`typesafe/jev-1.13`), then OpenRouter's
  decisions catalogue or TypeSafe's list. It is `[]` when the key was rejected
  or not given.
- `engine.decisionModels.providers()` lists the transports with a decisions
  API: `[{ id: "openrouter", label }, { id: "typesafe", label, defaultModel }]`.
- Any other provider is `invalid_argument`. A custom decisions provider needs a
  `baseUrl`, and this method deliberately takes none, so it makes no
  caller-directed requests.
- `detail` never contains the key.

### Embeddings: `engine.embeddings`

For an app's own embeddings setup screen, with what `phantombot embedding`
offers: list a provider's embedding models and prove a choice with a live
one-token embed, which is also where `dims` comes from. Nothing is stored;
save with `persona.configure`, then call `persona.memory.refresh()`.

```ts
const list = await engine.embeddings.check({ provider: "openai-compatible", baseUrl, apiKey });
// { status: "unchecked", detail: "choose a model", models: ["bge-m3", ...] }
const proof = await engine.embeddings.check({ provider: "openai-compatible", baseUrl, apiKey, model: picked });
if (proof.status === "verified") {
  await aria.configure({ embeddings: { provider: "openai-compatible", baseUrl, apiKey, model: picked, dims: proof.dims } });
  await aria.memory.refresh();
}
```

- `"verified"`: the embed with `model` worked. `"failed"`: it was refused or
  errored; `detail` says why. `"unchecked"`: nothing to embed with yet (no
  Gemini key, or no OpenAI-compatible `model`).
- Gemini has one model (`gemini-embedding-001`, the default). OpenAI-compatible
  models come from the endpoint's Models API, filtered to embedding models; `[]`
  when it lists none, so offer a typed model id.
- `engine.embeddings.providers()` lists `gemini`, the Pi presets (`openai`,
  `openrouter`, `mistral`, `together`, `fireworks`) and `openai-compatible`
  (`needsBaseUrl: true`, `keyOptional: true`). Each preset carries
  `transport: { provider: "openai-compatible", baseUrl }`.
- A preset id works in `check` and `configure` in place of `baseUrl`: its own
  endpoint always wins (a caller `baseUrl` is ignored); `check` without a key
  answers `"unchecked"`, `configure` requires one and stores the choice as
  `openai-compatible` + the preset URL. When the
  preset's `/models` lists nothing recognisable, its known embedding models
  are returned instead.
- `apiKey` is optional for OpenAI-compatible (local llama-server, Ollama).
- `baseUrl` must be http(s) without credentials, query or fragment.
- `detail` never contains the key.

### `persona.configure({ brain?, decisionModel?, embeddings? })`

`configure` writes to the persona's **own** `config.toml`, never the root-wide
file, so one persona's settings cannot leak into another's. Keys go to the
persona's **encrypted vault** and are never written to `config.toml` or
mirrored into `process.env`.

Only the fields you pass change. For optional models, `""` clears the value
and omitting it keeps the stored one. Omitting `apiKey` keeps the stored key
**for the same provider only**: the native key is one vault slot, so changing
`native.provider` while a key is stored requires the new provider's `apiKey` in
the same call. Otherwise `configure` rejects with `invalid_argument` and writes
nothing, rather than send the previous provider's credential to the new one.

```ts
await aria.configure({
  brain: {
    chain: ["native", "claude"],                 // fallback order
    native: { provider, model, coderModel?, visionModel?, apiKey? },
  },
  decisionModel: {
    provider?, model?, baseUrl?, keyName?, apiKey?,   // any decisions provider; see decide()
    judge?: boolean | { threshold?, timeoutMs? },  // screen untrusted turns
    router?: boolean | { timeoutMs? },             // pick primary vs coder per turn
  },
  embeddings: { provider: "gemini", apiKey, model?, dims? }
            | { provider: "openai-compatible", baseUrl, model, apiKey?, dims? }
            | { provider: "<preset id>", model, apiKey, dims? }   // from embeddings.providers()
            | { provider: "none" },                // hybrid memory search
});
```

Settings apply live: the next search and the next turn read them, and a
running PhantomChat channel is restarted to pick them up. If that restart
fails, `configure` still resolves (the settings are saved) and the channel's
status turns `"failed"`. An `openai-compatible` call without `apiKey` removes
any stored key, so a key for the previous endpoint is never sent to the new one.

`persona.brain()` reads the native routing back for an edit screen:
`{ provider?, model?, baseUrl?, hasKey }` (`baseUrl` only for a
bring-your-own-endpoint provider; never the key). `persona.brainCheck()` runs
`providers.check` with the STORED key against that provider (and its stored
`baseUrl`) only, returning a `ProviderCheck`; with no stored provider or key it
answers `"unverified"` with no models.

#### PhantomOps platform models

A persona whose native brain is `phantomops` can inherit the models its
PhantomOps server configured centrally. `persona.platformModels()` asks the
gateway with the STORED token (it never leaves the engine) and returns
`{ status, detail, embeddings?, embeddingsDims?, tts?: { model, voices }, decision?, stt? }`;
a missing field means the server has none for that slot. Before a persona
holds the token (an add-contact screen), `engine.platformModels.check(apiKey)`
answers the same question against the PhantomOps endpoint (never a
caller-chosen host). Configure a present
slot with `provider: "phantomops"` and no key or endpoint:

```ts
await ops.configure({
  embeddings: { provider: "phantomops" },  // width: platformModels().embeddingsDims, or measured here
  decisionModel: { provider: "phantomops", judge: true, router: true },
  voice: {
    tts: { enabled: true, provider: "phantomops", voice: "nova" },  // a Voice ID from platformModels().tts.voices
    stt: { enabled: true, provider: "phantomops" },
  },
});
```

Every slot uses the brain's endpoint and token, so there is one credential:
voice, the decision model and embeddings all read the brain key by name, so a
rotation by any writer reaches every slot. The gateway picks the model.
`configure` refuses `phantomops` on any other brain, and refuses an `apiKey`,
`baseUrl`, `keyEnv` or `keyName` with it. Switching the brain away from
PhantomOps turns every borrowed slot off (embeddings to `none`, the decision
judge and router off, voice off), so the new provider's key is never sent to
PhantomOps. The same rule holds at load time for every other writer of the
brain (the `phantombot harness` brain wizard, a hand edit): while the brain is not PhantomOps, a
voice or decision slot keyed to the brain key, and embeddings on the
PhantomOps endpoint, are treated as off. Embeddings need a vector width:
`configure` takes `dims` or measures it with one embed, and refuses when it
cannot.

Other secret helpers: `persona.secrets.set(name, value)`, `.has(name)` and
`.delete(name)`.

### `persona.turn(options)` → `TurnStream`

```ts
interface TurnOptions {
  message: string;
  source: "untrusted" | "principal";
  conversation?: string;   // keeps history under "app:<key>"; omit for a stateless turn
  history?: boolean;       // default: true when conversation is set
  tools?: "none" | "full" | { allow: string[] };
  workingDir?: string;     // absolute; default the persona dir
  instructions?: string;   // appended to the system prompt for this turn
  signal?: AbortSignal;
}
```

A turn streams these `EngineEvent`s:

| Event | When |
|---|---|
| `{ type: "text", text }` | a delta of the reply, in order |
| `{ type: "tool", title, kind?, locations? }` | a tool call; only with tools enabled |
| `{ type: "status", note }` | progress, fallback or resume notes |
| `{ type: "held", message }` | **terminal**: the screen held the message |
| `{ type: "done", text, held: false }` | **terminal**: the reply |
| `{ type: "error", code, message }` | **terminal**: the turn failed |

How to consume a turn:

- Iterate the stream, call `result()`, or both. `result()` resolves with
  `{ text, held, conversation }` or rejects with an `EngineError`.
- A stream can be consumed once.
- Breaking out of the loop, calling `cancel()` or aborting `signal` kills the
  harness's process group. A cancelled turn rejects with `cancelled`.

`persona.ask(options)` is `turn(options).result()`.

### `persona.askJson({ ..., schema, jsonSchema?, retries? })`

`askJson` runs a turn whose answer must be JSON. Pass a validator in `schema`:
any [Standard Schema](https://standardschema.dev) (Zod 3.24+, Valibot,
ArkType), or a function that returns the value or throws. `jsonSchema` is shown
to the model so it knows the shape to produce; it is strongly recommended.

Replies can be bare JSON, a fenced block, or JSON embedded in prose.

When an answer is invalid, the engine retries and tells the model what was
wrong:

- **Default:** one retry with `tools: "none"`, **zero** otherwise. A retry
  re-runs the whole turn, and a turn with tools may already have had side
  effects.
- **Out of attempts:** rejects with `schema_invalid`.
- **Held message:** rejects with `held`.

Resolves `{ value, attempts, text, held, conversation }`.

### `persona.decide({ instructions, state, questions, timeoutMs? })`

`decide` sends typed questions to the persona's decision model. There is no
harness and no tools, and a call usually takes a few hundred milliseconds.

The decision model is a slot, not a vendor. TypeSafe Jev (`typesafe/jev-1.13`)
is the default today, reached through the built-in `openrouter` or `typesafe`
transports. Any service implementing the same decisions API can fill the slot.
Give it a provider name, its `baseUrl`, its `model` and the vault `keyName`
its key lives under:

```ts
await aria.configure({
  decisionModel: {
    provider: "acme",
    baseUrl: "https://decide.acme.example/v1",
    model: "acme/decider-2",
    keyName: "ACME_DECISIONS_KEY",
    apiKey,
  },
});
```

A custom provider without `baseUrl` is refused at `configure`. The engine never
guesses where to send a credential. Switching provider resets `model`,
`baseUrl` and `keyName` to the new provider's defaults unless you pass them
in the same call. Both rules are the ones `phantombot decision-model` follows.

```ts
const d = await aria.decide({
  instructions: "Triage support tickets.",
  state: ticketText,
  questions: {
    team: { type: "choice", instructions: "Which team?", criteria: { billing: "money", technical: "outages" } },
    urgency: { type: "score", instructions: "How urgent?", criteria: ["week", "day", "hours", "now"] },
  },
});
d.answers.team;    // { type: "choice", choice: "billing", probabilities, confidence }
d.answers.urgency; // { type: "score", score: 2.1, probabilities, confidence }
```

- A `choice` question allows at most 255 options.
- A `score` question allows at most 10 levels, lowest first. `score` is the
  expected level, from `0` to `levels - 1`.
- Failures reject with `not_configured` or `decision_unavailable`. The engine
  never guesses an answer.

### PhantomChat channel: `persona.phantomchat`

The engine can host a persona's PhantomChat channel in-process: its own npub,
answering the allowed npubs over NIP-17 DMs, like the daemon's channel.

```ts
await aria.phantomchat.info();          // { npub | null, configured, allowedNpubs } — never mints a key
const r = await aria.phantomchat.allow(principalNpub, { relays? });
// { npub, added, restart: "none" | "restarted" | "failed", error? }
await aria.phantomchat.disallow(npub);  // { removed, restart, error? }; refuses the last npub
await aria.phantomchat.start({ displayName? });   // resolves when running
aria.phantomchat.status();              // { state: "stopped"|"starting"|"running"|"failed", npub?, relays?, error? }
const off = aria.phantomchat.onStatus((s) => render(s));
await aria.phantomchat.stop();
```

- `allow` creates the identity and channel file on first use. A channel with
  an empty allowlist never starts: an app-hosted persona always has a principal.
- `allow`/`disallow` restart a running channel so it reads the new list. They
  never reject once the change is saved: a failed restart is
  `restart: "failed"` with `error`, and status `"failed"`. Show "restart
  needed" and call `start()` again.
- Messages from allowed npubs are trusted (principal) turns. Inside the
  engine, `/update` and `/restart` are refused, and so are `/model <slug>` and
  `/model clear`, since they would restart the host; `/model` and
  `/model list` still answer.

### Memory

```ts
await aria.memory.capture("Deploys happen on Thursdays", { tags: ["norm"] });
await aria.memory.search("deploy day", { limit: 5, scope: "all" }); // MemoryHit[]
```

- `capture` indexes the note right away. The heartbeat later promotes tagged
  notes to drawers, as it does on the daemon.
- `search` uses the CLI's BM25F search, hybrid when embeddings are configured.
- `refresh()` brings the index up to date: re-indexes changed `memory/` and
  `kb/` files and embeds changed chunks with the configured provider. The
  daemon's heartbeat does this; the engine runs no heartbeat, so call it after
  configuring embeddings and then on a timer. It is incremental, and it reports
  an index failure in `error` instead of rejecting.

```ts
await aria.memory.refresh(); // { indexed, removed, embedded, embedFailed, error? }
```

## Errors

Every public failure is an `EngineError` with a stable `code`:

| Code | Meaning |
|---|---|
| `invalid_root` | `root` is missing, relative, or cannot be created |
| `root_locked` | another engine owns this root |
| `engine_closed` | the engine was closed |
| `persona_not_found` | the persona is missing, or the name is invalid |
| `persona_exists` | `create` found the name taken |
| `invalid_argument` | a caller-supplied argument is invalid |
| `not_configured` | no harness, no harness the turn or the threat screen can run tool-less, or no decision model |
| `harness_failed` | every harness in the chain failed, including a spawn refused because the persona's vault could not be read |
| `cancelled` | the turn was cancelled |
| `schema_invalid` | structured output never validated |
| `held` | `askJson` on a held message |
| `decision_unavailable` | the decision model failed |
| `write_failed` | a config or vault write failed |

New codes may be added. An existing code is never repurposed.

## Conversations and privacy

Conversation keys are namespaced `app:<key>`, so they cannot collide with a
chat channel's history.

- **Turns are stamped `private`.** One end user's turns never surface in
  another user's conversation or in a Telegram group.
- **An app conversation is treated as multi-party.** The persona's private
  memories stay out of it, because your end users are third parties.

## Not included (yet)

- **Scheduled maintenance.** The engine does not drive the heartbeat or the
  nightly distillation. Captured notes and conversation turns are searchable
  immediately, but tagged notes are not promoted to drawers and days are not
  distilled (`persona.memory.refresh()` covers the index and embeddings part).
  Do not point `phantombot heartbeat` at an engine root as a
  workaround: the heartbeat also heals the host's service units. Engine-driven
  maintenance is the next step.
- **`decide()` in doctor's decision-model telemetry.** The judge and the
  router still record their fallbacks, and `phantombot doctor` reports them.
  A failed `decide()` rejects to your application instead of falling back,
  and it is not recorded there.
- **Telegram.** It stays in the daemon. PhantomChat can be hosted; see above.
- **Node and Deno.**

## Credentials and `process.env`

`configure` and `secrets.set` write to the persona's encrypted vault and never
to `process.env`. Before each harness spawn the engine builds a **per-spawn
environment**: a copy of your `process.env` with the persona's vault applied
on top. The child sees that copy; nothing is written back.

- **Inside an engine the vault wins.** A vault value overrides a variable of
  the same name that your application exported. The daemon follows the
  opposite rule, where an operator's shell export is sticky. Inside an
  application that rule would silently hand your process's key to every
  persona, so it does not apply here. A shadowed name is logged once per
  persona.
- **Your `process.env` is never written.** One persona's secrets are not
  visible to your code, to libraries in your process, to subprocesses you
  spawn, or to another persona's turn. There is no shared state between
  concurrent turns.
- **Ambient variables still reach the child.** A variable your process defines
  that the vault does not name is inherited as usual (`PATH`, proxies, and
  so on). To keep a host credential away from a persona's harness, store the
  persona's own value under that name or do not define it in the process.
- **Spawns made for a persona use its vault.** The threat judge and durable
  fact extraction invoke the harness without a persona identity; under an
  engine they still authenticate as the persona whose turn is running.
- **A vault that cannot be read fails closed.** If the persona's vault cannot
  be opened, or the persona directory does not exist, the spawn is refused
  and the turn fails with `harness_failed` (the message names the persona);
  the harness never runs with your process's credentials in the vault's
  place. A single row that cannot be decrypted is withheld together with any
  variable of the same name from your environment, and the rest of the vault
  still applies. The daemon keeps its more tolerant rules; they are right on
  an operator's own machine and wrong for a tenant.

## Voice models

`engine.voiceModels.providers()` lists the Pi presets (`openai`: TTS+STT,
`openrouter`: TTS+STT, `groq`: STT, `mistral`: STT), then the TUI's `elevenlabs`
and `openai-compatible` (`needsBaseUrl: true`) transports. Each entry carries
`modalities`; each preset carries `transport: { provider: "openai-compatible",
baseUrl }`. `voiceModels.check({modality: 'tts' | 'stt', provider, apiKey, baseUrl?,
model?, voice?})` reuses the TUI's key validation and separate speech/transcription
catalogues. For a preset its own endpoint always wins (a caller `baseUrl` is
ignored), a key is required, a modality it does not serve is `invalid_argument`,
and its known models fill the list when `/models` has no audio metadata. No key
is saved by discovery; `models` may be empty on an endpoint without modality
metadata, where the TUI's typed model fallback remains available.
TTS voices belong to the selected model; supplying `voice` also proves an
unlisted pair with the TUI's validation helper.

`persona.configure({voice: {tts?, stt?}})` writes independent directions. Each
full direction has `enabled`, `provider` (a preset id is stored as
`openai-compatible` + its URL), `model`, `keyEnv`, optional `baseUrl`,
`voice`, `speed` and `apiKey`. Secrets go into the persona vault before metadata
is saved. An endpoint/provider change requires a new key. `{enabled: false}`
retains configuration and keys. Re-enable with the full retained metadata and
omit `apiKey` to keep that direction's key. A running channel restarts, with
failures visible on `phantomchat.status()`.

Existing `[voice]` configurations retain their full-loop behaviour until a
`[voice.tts]` or `[voice.stt]` direction is stated. An explicit TUI/CLI voice save
replaces independent directions with its unified full-loop configuration.

PhantomChat peers may use encrypted `phantomchat-voice-models` control requests
(`get`, `set`) to select models on a remote runtime. Only fresh requests from a
configured allowlisted principal are accepted, never TOFU/open-bot senders or
group context. The remote endpoint and vault key must already match the app's
Settings provider; the protocol cannot provision or retrieve credentials, change
endpoints, or run tools. Both directions may be disabled and later restored.
A failed, incompatible or unsupported remote operation is never a successful
local save. Messages also carry the existing local-tools control tag so older
engines discard them before the turn pipeline. Shutdown drains outstanding
configuration work before releasing the engine root.

## Bounded security

`persona.security.configure(policy)` and `persona.security.policy()` configure the same owner-controlled bounded workflows as the standalone runtime. Treat these as privileged application methods; never expose them as model tools or end-user endpoints. See [bounded security](bounded-security.md) for the policy schema and platform contract.
