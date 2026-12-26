/*
 * Builds the Windows console launcher (app/console) and stages it as
 * src-tauri/binaries/phantomyard-ai.com, the resource tauri.windows.conf.json
 * installs to <install dir>\bin. Run by `tauri build` on Windows
 * (beforeBuildCommand, cwd app/); harmless to run by hand anywhere.
 *
 *   node scripts/console-launcher.mjs
 *
 * A .com is an ordinary PE file: both shells try PATHEXT's .COM before .EXE,
 * which is the only reason for the name.
 */
import {execFileSync} from 'node:child_process';
import {copyFileSync, mkdirSync} from 'node:fs';
import {join, resolve} from 'node:path';

const appDir = resolve(import.meta.dirname, '..');
const triple = process.env.TAURI_ENV_TARGET_TRIPLE || '';
const args = ['build', '--release', '--locked', '-p', 'phantomyard-ai-console'];
if(triple) args.push('--target', triple);
execFileSync('cargo', args, {cwd: appDir, stdio: 'inherit'});

const exe = process.platform === 'win32' ? 'phantomyard-ai-console.exe' : 'phantomyard-ai-console';
const built = join(appDir, 'target', ...(triple ? [triple] : []), 'release', exe);
const staged = join(appDir, 'src-tauri', 'binaries', 'phantomyard-ai.com');
mkdirSync(join(appDir, 'src-tauri', 'binaries'), {recursive: true});
copyFileSync(built, staged);
console.log(staged);
