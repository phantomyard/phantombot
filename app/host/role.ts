/*
 * What one run of the phantombot host is for, decided from argv before any
 * engine code runs. Kept apart from host.ts so the rule is testable.
 *
 *   __pi <args>          the embedded Pi engine (the native harness re-execs this binary)
 *   --version            {phantombot, pi, bun} JSON, the packaging probe
 *   --root <dir> ...     the desktop app's JSON-lines engine (host.rs always puts --root first)
 *   anything else        the full phantombot CLI, on the normal phantombot data.
 *                        The phantomyard-ai front door (src-tauri/src/front.rs) sends
 *                        every command it has not ported here, and the CLI re-execs
 *                        this binary for its own internal subcommands.
 */
import {EMBEDDED_PI_SUBCOMMAND} from '../../src/lib/embeddedPi.ts';

export type HostRole = 'pi' | 'probe' | 'serve' | 'cli' | 'blocked';

/**
 * CLI commands that would act on the wrong binary: `update` swaps
 * process.execPath (this app's engine) for a phantombot release, and
 * install/uninstall register or remove it as the system's phantombot. They
 * stay on the standalone phantombot until the migration step (S-last).
 */
export const BLOCKED_COMMANDS = new Set(['update', 'install', 'uninstall']);

export function blockedMessage(command: string): string {
  return `phantomyard-ai: '${command}' is not available here yet. Use the standalone phantombot for it until Phantomyard takes over phantombot (S-last in app/PLAN.md).\n`;
}

/** `args` = process.argv.slice(2). */
export function hostRole(args: readonly string[]): HostRole {
  if(args[0] === EMBEDDED_PI_SUBCOMMAND) return 'pi';
  if(args.length === 1 && args[0] === '--version') return 'probe';
  if(args[0] === '--root') return 'serve';
  const command = args.find((a) => !a.startsWith('-'));
  if(command && BLOCKED_COMMANDS.has(command) && !args.includes('--help') && !args.includes('-h')) return 'blocked';
  return 'cli';
}
