/*
 * The desktop services the Electron main process used to run, moved into the
 * phantombot host so the Tauri shell stays a thin OS layer.
 *
 * Two entry points, both answering the shell's requests:
 *  - `phantombot(method, params)`: one allowlisted engine call, plus the side
 *    effects Electron main ran around it (new personas inherit the Decision
 *    Model and Embeddings settings and drop a stale Voice ID; a brain change
 *    moves a contact onto or off its PhantomOps server's models).
 *  - `desktop(method, args)`: the `desktop.*` methods behind
 *    window.phantomchatDesktop's decisionModel / embeddings / voiceModels /
 *    localPersonas / localTools APIs. `args` is the positional argument list
 *    the page passed, validated here exactly as Electron main did.
 *
 * The page caller check (only the app's own top frame) runs in the shell
 * before anything reaches this file.
 */
import {homedir} from 'node:os';
import {existsSync} from 'node:fs';
import {join} from 'node:path';
import {DecisionModelSettings, inheritOnCreate, type KeyCipher} from './desktop/decisionModel';
import {EmbeddingsSettings} from './desktop/embeddings';
import {VoiceModels, type PhantombotResult} from './desktop/voiceModels';
import {adoptedFile, adoptPlatformContacts, brainProvider, brainTarget, followBrainChange} from './desktop/platformModels';
import {allowOnLocalPersona, findPhantombot, listLocalPersonas, phantombotCandidates} from './desktop/localPersonas/scan';
import {LocalToolsHost, type ToolResult} from './desktop/localTools/host';

export type EngineCall = (method: string, params: Record<string, unknown>) => Promise<PhantombotResult>;

export const DESKTOP_METHODS = [
  'desktop.decisionModel.get',
  'desktop.decisionModel.check',
  'desktop.decisionModel.save',
  'desktop.embeddings.get',
  'desktop.embeddings.providers',
  'desktop.embeddings.check',
  'desktop.embeddings.save',
  'desktop.voiceModels',
  'desktop.localPersonas.list',
  'desktop.localPersonas.allow',
  'desktop.localTools.setOwner',
  'desktop.localTools.enabled',
  'desktop.localTools.set',
  'desktop.localTools.message'
] as const;

export type DesktopMethod = (typeof DESKTOP_METHODS)[number];

export function isDesktopMethod(value: unknown): value is DesktopMethod {
  return typeof value === 'string' && (DESKTOP_METHODS as readonly string[]).includes(value);
}

export const EMBEDDINGS_FIRST_REFRESH_MS = 60_000;
export const EMBEDDINGS_REFRESH_MS = 30 * 60_000;
export const ADOPT_PLATFORM_DELAY_MS = 45_000;

export interface DesktopServicesOptions {
  /** The app's data dir (Electron's userData): settings files live here. */
  dataDir: string;
  /** The engine root (<dataDir>/phantombot). */
  root: string;
  call: EngineCall;
  cipher: KeyCipher;
  log: (line: string) => void;
  /** The phantombot installed on this PC, for Scan. Injectable for tests. */
  installedPhantombot?: () => string | undefined;
}

const failure = (err: unknown) => ({ok: false, error: err instanceof Error ? err.message : String(err)});

export function createDesktopServices(opts: DesktopServicesOptions) {
  const {call, cipher, log, dataDir} = opts;
  const decisionModel = new DecisionModelSettings({
    file: join(dataDir, 'decision-model.json'),
    call,
    cipher,
    log: (line) => log(`[decision-model] ${line}`)
  });
  const embeddings = new EmbeddingsSettings({
    file: join(dataDir, 'embeddings.json'),
    call,
    cipher,
    log: (line) => log(`[embeddings] ${line}`)
  });
  // Lazy, exactly like Electron's ensureVoiceModels(): an existing
  // voice-models.enc that cannot be opened (no OS keystore, corrupt
  // ciphertext or JSON) throws HERE, so it must stay local to the voice
  // methods — constructing it eagerly would kill the whole sidecar at start.
  // A failed open is retried on the next voice call; a good one is cached.
  let voiceStore: VoiceModels | undefined;
  const voiceModels = () => voiceStore ??=
    new VoiceModels(join(dataDir, 'voice-models.enc'), cipher, (method, params) => call(method, params ?? {}));
  const localTools = new LocalToolsHost({
    dataDir: join(dataDir, 'local-tools'),
    tools: {
      run: async(runId, tool, args, timeoutMs) => {
        const res = await call('tools.run', {callId: runId, tool, args, ...(timeoutMs ? {timeoutMs} : {})});
        return res.ok ? res.value as ToolResult : {status: 'error', output: res.error.message};
      },
      cancel: async(runId) => {
        await call('tools.cancel', {callId: runId});
      }
    }
  });
  const installed = opts.installedPhantombot ??
    (() => findPhantombot(phantombotCandidates(process.env, process.platform, homedir())));

  async function phantombot(method: string, params: Record<string, unknown>, run: EngineCall): Promise<PhantombotResult> {
    // A brain save may move a contact onto or off PhantomOps: note where it was.
    const brain = brainTarget(method, params);
    const brainBefore = brain ? await brainProvider(call, brain.persona).catch(() => '') : '';
    const result = await run(method, params);
    // Every new persona inherits the Decision Model setting (issue #449).
    await inheritOnCreate(decisionModel, method, params, result);
    await inheritOnCreate(embeddings, method, params, result);
    if(result.ok && method === 'personas.create') {
      // A new persona has no Voice ID yet: this only drops a stale one.
      try { await voiceModels().applyNewPersona(String(params.persona)); } catch{/* not this persona's failure */}
    }
    if(result.ok && brain) {
      // Best-effort and self-logging: detached so the Save returns at once.
      void followBrainChange(call, brain.persona, brainBefore, brain.provider, {
        reapplyAppWide: async(persona) => {
          await decisionModel.applyTo(persona);
          await embeddings.applyTo(persona);
        },
        resetVoice: async(persona) => {
          try { await voiceModels().resetPersona(persona); } catch{/* not this persona's failure */}
        },
        log: (line) => log(`[platform-models] ${line}`)
      });
    }
    return result;
  }

  async function desktop(method: DesktopMethod, args: unknown[]): Promise<unknown> {
    const [a, b, c] = args;
    switch(method) {
      case 'desktop.decisionModel.get':
        return decisionModel.state();
      case 'desktop.decisionModel.check':
        try { return {ok: true, value: await decisionModel.check(a, b)}; } catch(err) { return failure(err); }
      case 'desktop.decisionModel.save':
        return decisionModel.save(a);
      case 'desktop.embeddings.get':
        return embeddings.state();
      case 'desktop.embeddings.providers':
        return embeddings.providers().catch(() => []);
      case 'desktop.embeddings.check':
        try { return {ok: true, value: await embeddings.check(a)}; } catch(err) { return failure(err); }
      case 'desktop.embeddings.save':
        return embeddings.save(a);
      case 'desktop.voiceModels':
        try { return await voiceModels().handle(a, b); } catch{
          return {ok: false, error: {code: 'unavailable', message: 'Encrypted voice settings are unavailable'}};
        }
      case 'desktop.localPersonas.list':
        return listLocalPersonas(installed(), typeof a === 'string' ? a : '');
      case 'desktop.localPersonas.allow':
        if(typeof a !== 'string' || typeof b !== 'string') {
          return {ok: false, error: {code: 'failed', message: 'persona and npub must be strings'}};
        }
        return allowOnLocalPersona(installed(), a, b);
      case 'desktop.localTools.setOwner':
        if(typeof a !== 'string') return {enabled: [], capability: null};
        localTools.setOwner(a);
        return {enabled: localTools.enabled(), capability: localTools.capability()};
      case 'desktop.localTools.enabled':
        return localTools.enabled();
      case 'desktop.localTools.set':
        // Adding a phantom to the desktop app is the grant; the contact name is unused.
        if(typeof a !== 'string' || typeof b !== 'boolean') return {enabled: false, notify: null};
        return localTools.setLocalAccess(a, b);
      case 'desktop.localTools.message': {
        if(typeof a !== 'string') return [];
        const g = c && typeof c === 'object' &&
          typeof (c as any).isSession === 'boolean' && Array.isArray((c as any).members) ?
          {isSession: (c as any).isSession as boolean, members: ((c as any).members as unknown[]).filter((m): m is string => typeof m === 'string')} :
          null;
        return localTools.handleMessage(a, b, g);
      }
    }
  }

  /** Background jobs Electron main ran on timers. Returns a stop function. */
  function startBackground(): () => void {
    const refresh = () => void embeddings.refreshAll().catch((err) => log(`[embeddings] refresh failed ${String(err)}`));
    const first = setTimeout(refresh, EMBEDDINGS_FIRST_REFRESH_MS);
    const every = setInterval(refresh, EMBEDDINGS_REFRESH_MS);
    // Contacts already on PhantomOps move onto their server's models once.
    const adopt = existsSync(opts.root) ? setTimeout(() => void adoptPlatformContacts(
      call,
      adoptedFile(join(dataDir, 'platform-models-adopted.json')),
      {
        adoptVoice: (persona, voices) => voiceModels().adoptPlatformVoice(persona, voices),
        log: (line) => log(`[platform-models] ${line}`)
      }
    ), ADOPT_PLATFORM_DELAY_MS) : undefined;
    return () => {
      clearTimeout(first);
      clearInterval(every);
      if(adopt) clearTimeout(adopt);
    };
  }

  return {phantombot, desktop, startBackground};
}
