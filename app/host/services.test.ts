import {afterEach, describe, expect, it} from 'bun:test';
import {mkdtempSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {randomBytes} from 'node:crypto';
import {createKeyCipher} from './cipher';
import {createDesktopServices, DESKTOP_METHODS, isDesktopMethod} from './services';
import {PHANTOMBOT_METHODS} from './methods';

const dirs: string[] = [];
afterEach(() => {
  for(const d of dirs.splice(0)) rmSync(d, {recursive: true, force: true});
});

function services(appKey: Buffer | null = randomBytes(32), voiceFile?: Buffer | string) {
  const dataDir = mkdtempSync(join(tmpdir(), 'pyai-services-'));
  dirs.push(dataDir);
  if(voiceFile !== undefined) writeFileSync(join(dataDir, 'voice-models.enc'), voiceFile);
  const calls: {method: string; params: Record<string, unknown>}[] = [];
  const s = createDesktopServices({
    dataDir,
    root: join(dataDir, 'phantombot'),
    call: async(method, params) => {
      calls.push({method, params});
      return {ok: true, value: method === 'personas.list' ? [] : null};
    },
    cipher: createKeyCipher(appKey ?? undefined),
    log: () => {},
    installedPhantombot: () => undefined
  });
  return {s, calls, dataDir};
}

describe('desktop services', () => {
  it('desktop and engine method names never overlap', () => {
    for(const m of DESKTOP_METHODS) expect((PHANTOMBOT_METHODS as readonly string[]).includes(m)).toBe(false);
    expect(isDesktopMethod('desktop.decisionModel.get')).toBe(true);
    expect(isDesktopMethod('desktop.anything')).toBe(false);
  });

  it('reports canStoreKey from the OS keystore', async() => {
    expect((await services().s.desktop('desktop.decisionModel.get', [])) as any).toMatchObject({canStoreKey: true});
    expect((await services(null).s.desktop('desktop.decisionModel.get', [])) as any).toMatchObject({canStoreKey: false});
    expect((await services(null).s.desktop('desktop.embeddings.get', [])) as any).toMatchObject({canStoreKey: false});
  });

  it('validates page arguments exactly as Electron main did', async() => {
    const {s} = services();
    expect(await s.desktop('desktop.localTools.setOwner', [42])).toEqual({enabled: [], capability: null});
    expect(await s.desktop('desktop.localTools.set', ['npub', 'yes'])).toEqual({enabled: false, notify: null});
    expect(await s.desktop('desktop.localTools.message', [null, {}, null])).toEqual([]);
    expect(await s.desktop('desktop.localPersonas.allow', ['kai', 7])).toMatchObject({ok: false, error: {code: 'failed'}});
    expect(await s.desktop('desktop.localPersonas.list', ['npub'])).toMatchObject({ok: false, error: {code: 'not_installed'}});
  });

  it('an engine call goes through the given runner and returns its result', async() => {
    const {s} = services();
    const result = await s.phantombot('info', {}, async() => ({ok: true, value: {phantombot: 'x'}}));
    expect(result).toEqual({ok: true, value: {phantombot: 'x'}});
  });

  // Electron opened voice-models.enc lazily and answered a broken store with
  // {code:'unavailable'}; an eager open would throw out of startup and kill
  // the sidecar (every page call -> host_exited).
  describe('a voice-models.enc that cannot be opened stays local to voice', () => {
    const unopenable: [string, Buffer | null, () => Buffer | string][] = [
      ['no OS keystore', null, () => createKeyCipher(randomBytes(32)).encrypt('{}')],
      ['corrupt ciphertext', randomBytes(32), () => randomBytes(64)],
      ['sealed with another key', randomBytes(32), () => createKeyCipher(randomBytes(32)).encrypt('{}')],
      ['valid ciphertext, not JSON', Buffer.alloc(32, 7), () => createKeyCipher(Buffer.alloc(32, 7)).encrypt('not json')]
    ];
    for(const [name, key, file] of unopenable) {
      it(name, async() => {
        let built: ReturnType<typeof services> | undefined;
        expect(() => { built = services(key, file()); }).not.toThrow();
        const {s} = built!;
        expect(await s.desktop('desktop.voiceModels', ['get'])).toMatchObject({ok: false, error: {code: 'unavailable'}});
        // Every other service still answers.
        expect((await s.desktop('desktop.decisionModel.get', [])) as any).toHaveProperty('canStoreKey');
        expect(await s.phantombot('personas.create', {persona: 'kai'}, async() => ({ok: true, value: null})))
          .toEqual({ok: true, value: null});
        const stop = s.startBackground();
        stop();
      });
    }
  });
});
