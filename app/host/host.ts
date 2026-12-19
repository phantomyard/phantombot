/*
 * The phantombot host: the sidecar the phantomyard-ai desktop app ships next
 * to its main binary and spawns from the Tauri shell (src-tauri/src/host.rs).
 *
 * Compiled from this repo with `bun build --compile` (app/host/build.ts), so
 * the engine it embeds is phantombot at the same commit as the app.
 *
 * One binary, four roles, dispatched before anything else runs (role.ts):
 *   - `__pi <args>`: the embedded Pi engine. The engine's native harness
 *     re-executes this binary (process.execPath) with `__pi`, exactly as it
 *     re-executes the phantombot CLI.
 *   - `--version` alone: prints {phantombot, pi, bun} as JSON (packaging probe).
 *   - anything not starting with `--root`: the full phantombot CLI on the
 *     normal phantombot data (src/cliMain.ts). The phantomyard-ai front door
 *     sends unported commands here. The CLI's self-update, service install and
 *     editor registration are gated on a binary named `phantombot`, so they
 *     stay off under this name.
 *   - `--root <dir> --data <dir>`: open the engine on <dir> and
 *     serve JSON lines on stdin/stdout until stdin closes. The first stdin
 *     line is the shell's hello with the OS-keystore app key (cipher.ts);
 *     after that, engine methods (methods.ts) and the desktop services
 *     (services.ts) Electron main used to run.
 */
// The CLI's import graph first, in its own order (see src/index.ts on why it stays static).
import {runPhantombotMain} from '../../src/cliMain.ts';
import {EMBEDDED_PI_VERSION, runEmbeddedPi} from '../../src/lib/embeddedPi.ts';
import {createEngine} from '../../src/engine/index.ts';
import {VERSION} from '../../src/version.ts';
import {
  createBashTool,
  createEditTool,
  createFindTool,
  createGrepTool,
  createLsTool,
  createReadTool,
  createWriteTool
} from '@earendil-works/pi-coding-agent';
import {homedir} from 'node:os';
import {dirname} from 'node:path';
import {createDispatcher, type HostMessage, type LocalToolName, type ToolRunner} from './dispatch.ts';
import {createKeyCipher, parseHello} from './cipher.ts';
import {createRouter} from './router.ts';
import {createDesktopServices} from './services.ts';
import {blockedMessage, hostRole} from './role.ts';

const info = {phantombot: VERSION, pi: EMBEDDED_PI_VERSION, bun: Bun.version};

switch(hostRole(process.argv.slice(2))) {
  case 'pi':
    await runEmbeddedPi(process.argv.slice(3));
    break;
  case 'probe':
    process.stdout.write(JSON.stringify(info) + '\n');
    process.exit(0);
    break;
  case 'serve':
    await serve();
    break;
  case 'cli':
    await runPhantombotMain();
    break;
  case 'blocked':
    process.stderr.write(blockedMessage(process.argv.slice(2).find((a) => !a.startsWith('-'))!));
    process.exit(2);
    break;
}

async function serve(): Promise<void> {
  const flag = (name: string) => {
    const at = process.argv.indexOf(name);
    return at > 0 ? process.argv[at + 1] : undefined;
  };
  const root = flag('--root');
  // The app's data dir; settings files live next to the engine root.
  const dataDir = flag('--data') ?? (root ? dirname(root) : undefined);
  if(!root || !dataDir) {
    process.stderr.write('usage: phantombot-host --root <absolute dir> [--data <absolute dir>]\n');
    process.exit(2);
  }

  // stdout carries the protocol only, one JSON object per line. The engine
  // logs to stderr, which the app writes into its diagnostics log.
  const write = (message: HostMessage) => {
    process.stdout.write(JSON.stringify(message) + '\n');
  };
  const log = (line: string) => process.stderr.write(JSON.stringify({level: 'info', msg: line}) + '\n');

  const router = createRouter(write);
  const engine = await createEngine({root, log: 'stderr'});
  const dispatcher = createDispatcher(engine, info, router.emit, piToolRunner(homedir()));
  let services: ReturnType<typeof createDesktopServices> | undefined;
  let stopBackground = () => {};
  const startServices = (appKey: Buffer | undefined) => {
    services = createDesktopServices({
      dataDir,
      root,
      call: router.internalCall(dispatcher),
      cipher: createKeyCipher(appKey),
      log
    });
    stopBackground = services.startBackground();
    return services;
  };
  process.stdout.write(JSON.stringify({ready: info}) + '\n');
  // Provider contacts answer as soon as the app is up, not on first page call.
  void autostartChannels(engine, dispatcher);

  const pending = new Set<Promise<void>>();
  const decoder = new TextDecoder();
  let buffer = '';
  for await (const chunk of Bun.stdin.stream()) {
    buffer += decoder.decode(chunk, {stream: true});
    let newline: number;
    while((newline = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, newline).trim();
      buffer = buffer.slice(newline + 1);
      if(!line) continue;
      let value: unknown;
      try {
        value = JSON.parse(line);
      } catch{
        continue;
      }
      // The shell's first line carries the OS-keystore app key. A request
      // arriving first (an older shell) runs with no key: nothing is stored.
      if(!services) {
        const hello = parseHello(value);
        startServices(hello?.appKey);
        if(hello) continue;
      }
      // Requests run concurrently: a streaming turn must not block cancel.
      const task = router.handle(value, dispatcher, services!).finally(() => pending.delete(task));
      pending.add(task);
    }
  }

  // stdin closed: the app quit or crashed. Stop turns, release the root.
  stopBackground();
  dispatcher.cancelAll();
  await Promise.allSettled(pending);
  await engine.close();
  process.exit(0);
}

/** Pi's own built-in tools, one at a time, with no model and no agent loop. */
function piToolRunner(cwd: string): ToolRunner {
  const factories: Record<LocalToolName, (cwd: string) => any> = {
    bash: createBashTool,
    read: createReadTool,
    write: createWriteTool,
    edit: createEditTool,
    ls: createLsTool,
    find: createFindTool,
    grep: createGrepTool
  };
  return async(tool, args, signal) => {
    const raw = await factories[tool](cwd).execute(`local-${Date.now()}`, args, signal, () => {});
    const output = Array.isArray(raw?.content) ?
      raw.content.filter((part: any) => part?.type === 'text').map((part: any) => part.text).join('') :
      '';
    // bash reports its exit code in structuredContent; truncation in either.
    const structured = raw?.structuredContent;
    const truncated = !!(structured?.truncated || raw?.details?.truncation?.truncated);
    return {
      status: raw?.isError ? 'error' : 'ok',
      output,
      ...(typeof structured?.exit_code === 'number' ? {exit: structured.exit_code} : {}),
      ...(truncated ? {truncated: true} : {})
    };
  };
}

/** Start every persona whose channel is set up (an allowlist exists). */
async function autostartChannels(
  engine: Awaited<ReturnType<typeof createEngine>>,
  dispatcher: ReturnType<typeof createDispatcher>
): Promise<void> {
  let names: string[];
  try {
    names = await engine.personas.list();
  } catch(err) {
    process.stderr.write(JSON.stringify({level: 'warn', msg: 'autostart: list failed', error: String(err)}) + '\n');
    return;
  }
  for(const name of names) {
    try {
      const persona = engine.persona(name);
      const chat = await persona.phantomchat.info();
      if(!chat.configured || chat.allowedNpubs.length === 0) continue;
      await dispatcher.handle({id: -1, method: 'persona.phantomchat.start', params: {persona: name}});
    } catch(err) {
      process.stderr.write(JSON.stringify({level: 'warn', msg: 'autostart failed', persona: name, error: String(err)}) + '\n');
    }
  }
}
