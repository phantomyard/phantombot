import {describe, expect, it, vi} from 'bun:test';
import type {HostMessage} from './dispatch';
import {createRouter, type DispatcherLike, type ServicesLike} from './router';

function setup(answer: (req: {id: number; method: string; params: any}) => HostMessage[]) {
  const out: HostMessage[] = [];
  const router = createRouter((m) => out.push(m));
  const seen: any[] = [];
  const dispatcher: DispatcherLike = {
    handle: async(value: any) => {
      seen.push(value);
      for(const m of answer(value)) router.emit(m);
    }
  };
  const services: ServicesLike = {
    phantombot: vi.fn((method: string, params: Record<string, unknown>, run: any) => run(method, params)),
    desktop: vi.fn(async(method: string, args: unknown[]) => ({method, args}))
  };
  return {out, router, dispatcher, services, seen};
}

describe('host router', () => {
  it('runs an engine method through services with a private id and answers on the request id', async() => {
    const s = setup((req) => [{event: 'turn', turnId: 't1', data: 'delta'}, {id: req.id, result: 'pong'}]);
    await s.router.handle({id: 7, method: 'info', params: {}}, s.dispatcher, s.services);
    expect(s.seen[0].id).toBeLessThan(0);
    // The turn event goes out; the internal answer does not; the request id gets the result.
    expect(s.out).toEqual([{event: 'turn', turnId: 't1', data: 'delta'}, {id: 7, result: 'pong'}]);
  });

  it('passes an engine error through as an error', async() => {
    const s = setup((req) => [{id: req.id, error: {code: 'not_found', message: 'no persona'}}]);
    await s.router.handle({id: 3, method: 'persona.brain', params: {persona: 'x'}}, s.dispatcher, s.services);
    expect(s.out).toEqual([{id: 3, error: {code: 'not_found', message: 'no persona'}}]);
  });

  it('routes desktop methods with their positional args', async() => {
    const s = setup(() => []);
    await s.router.handle({id: 4, method: 'desktop.localTools.set', params: {args: ['npub', true, 'Kai']}}, s.dispatcher, s.services);
    expect(s.out).toEqual([{id: 4, result: {method: 'desktop.localTools.set', args: ['npub', true, 'Kai']}}]);
  });

  it('refuses unknown methods, bad params and non-positive ids', async() => {
    const s = setup(() => []);
    await s.router.handle({id: 5, method: 'vault.get', params: {}}, s.dispatcher, s.services);
    await s.router.handle({id: 6, method: 'info', params: []}, s.dispatcher, s.services);
    await s.router.handle({id: -9, method: 'info', params: {}}, s.dispatcher, s.services);
    await s.router.handle({id: 0, method: 'info', params: {}}, s.dispatcher, s.services);
    expect(s.out).toEqual([
      {id: 5, error: {code: 'invalid_argument', message: 'unknown method vault.get'}},
      {id: 6, error: {code: 'invalid_argument', message: 'params must be an object'}}
    ]);
    expect(s.seen).toEqual([]);
  });

  it('a service that throws answers internal instead of hanging the request', async() => {
    const s = setup(() => []);
    s.services.desktop = async() => { throw new Error('boom'); };
    await s.router.handle({id: 8, method: 'desktop.embeddings.get', params: {}}, s.dispatcher, s.services);
    expect(s.out).toEqual([{id: 8, error: {code: 'internal', message: 'boom'}}]);
  });
});
