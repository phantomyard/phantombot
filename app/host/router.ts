/*
 * Routes the shell's JSON-lines requests (stdin) to the engine dispatcher or
 * the desktop services, and writes their answers (stdout).
 *
 * The services also call the engine themselves (a Decision Model save
 * configures every persona). Those calls go through the same dispatcher with
 * NEGATIVE ids, whose answers are caught here and never reach stdout; the
 * shell only ever sends positive ids. Turn and channel events always go out.
 */
import {isPhantombotMethod} from './methods';
import type {HostMessage} from './dispatch';
import type {PhantombotResult} from './desktop/voiceModels';
import {isDesktopMethod, type DesktopMethod, type EngineCall} from './services';

export interface DispatcherLike {
  handle(value: unknown): Promise<void>;
}

export interface ServicesLike {
  phantombot(method: string, params: Record<string, unknown>, run: EngineCall): Promise<PhantombotResult>;
  desktop(method: DesktopMethod, args: unknown[]): Promise<unknown>;
}

const isRecord = (v: unknown): v is Record<string, unknown> => !!v && typeof v === 'object' && !Array.isArray(v);

export function createRouter(write: (message: HostMessage) => void) {
  const internal = new Map<number, (message: HostMessage) => void>();
  let nextInternal = -2; // -1 is the channel autostart's fire-and-forget id.

  /** The dispatcher's emit: internal answers resolve their caller, the rest go out. */
  const emit = (message: HostMessage) => {
    if('id' in message && internal.has(message.id)) {
      const settle = internal.get(message.id)!;
      internal.delete(message.id);
      settle(message);
      return;
    }
    write(message);
  };

  const internalCall = (dispatcher: DispatcherLike): EngineCall => (method, params) =>
    new Promise((resolve) => {
      const id = nextInternal--;
      internal.set(id, (message) => {
        resolve('error' in message ?
          {ok: false, error: message.error} :
          {ok: true, value: (message as {result: unknown}).result});
      });
      void dispatcher.handle({id, method, params});
    });

  async function handle(value: unknown, dispatcher: DispatcherLike, services: ServicesLike): Promise<void> {
    if(!isRecord(value) || typeof value.id !== 'number' || !Number.isSafeInteger(value.id) || value.id <= 0) return;
    const id = value.id;
    const params = value.params ?? {};
    if(!isRecord(params)) {
      write({id, error: {code: 'invalid_argument', message: 'params must be an object'}});
      return;
    }
    try {
      if(isDesktopMethod(value.method)) {
        const args = Array.isArray(params.args) ? params.args : [];
        write({id, result: await services.desktop(value.method, args)});
        return;
      }
      if(isPhantombotMethod(value.method)) {
        const result = await services.phantombot(value.method, params, internalCall(dispatcher));
        write(result.ok ? {id, result: result.value} : {id, error: result.error});
        return;
      }
      write({id, error: {code: 'invalid_argument', message: `unknown method ${String(value.method)}`}});
    } catch(err) {
      write({id, error: {code: 'internal', message: err instanceof Error ? err.message : String(err)}});
    }
  }

  return {emit, internalCall, handle};
}
