/*
 * Compiles the phantombot host (host.ts) into the sidecar the Tauri bundle
 * ships: app/src-tauri/binaries/phantombot-host-<rust triple>[.exe], the
 * name Tauri's `externalBin` expects. Writes engine.json next to it.
 *
 * WHICH ENGINE (PHANTOMBOT_HOST_ENGINE):
 *  - unset or `tree`: this checkout's src/. PR checks, local builds AND
 *    release.yml: the app ships the engine built from the same commit, in the
 *    same release, with the same version (release.yml stamps src/ first).
 *  - `latest`: the phantombot release GitHub marks Latest. A deliberate
 *    one-off only; no workflow uses it. The host files come from this
 *    checkout and are compiled inside a worktree of that tag.
 *  - `v1.2.3`: that tag, for a deliberate one-off. Tags from before the S1
 *    front door have no src/cliMain.ts; legacyCliMain() writes one from the
 *    tag's own src/index.ts.
 *
 * Target: PHANTOMBOT_HOST_TARGET (a Bun target such as bun-darwin-x64), else
 * this machine's OS with ARCH or the current arch.
 *
 *   bun app/host/build.ts            # build
 *   bun app/host/build.ts --resolve  # print the engine it would use
 */
import {execFileSync} from 'node:child_process';
import {cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {dirname, join, resolve} from 'node:path';

const hostDir = import.meta.dir;
const repoRoot = resolve(hostDir, '..', '..');
const outDir = join(repoRoot, 'app', 'src-tauri', 'binaries');
const repo = process.env.PHANTOMBOT_REPO ?? 'phantomyard/phantombot';

const RUST_TRIPLES: Record<string, string> = {
  'bun-linux-x64-baseline': 'x86_64-unknown-linux-gnu',
  'bun-linux-arm64': 'aarch64-unknown-linux-gnu',
  'bun-darwin-x64': 'x86_64-apple-darwin',
  'bun-darwin-arm64': 'aarch64-apple-darwin',
  'bun-windows-x64': 'x86_64-pc-windows-msvc',
  'bun-windows-arm64': 'aarch64-pc-windows-msvc'
};

export function bunTarget(platform: string = process.platform, arch: string = process.env.ARCH || process.arch): string {
  const os = ({linux: 'linux', darwin: 'darwin', win32: 'windows'} as Record<string, string>)[platform];
  if(!os) throw new Error(`no phantombot host target for ${platform}`);
  if(arch !== 'x64' && arch !== 'arm64') throw new Error(`no phantombot host target for ${arch}`);
  // Same choice as phantombot's own release: linux x64 uses the baseline
  // build so CPUs without AVX2 still run it.
  return `bun-${os}-${arch}${os === 'linux' && arch === 'x64' ? '-baseline' : ''}`;
}

/** The file name Tauri's externalBin looks for, for this Bun target. */
export function sidecarFileName(target: string): string {
  const triple = RUST_TRIPLES[target];
  if(!triple) throw new Error(`no Rust triple for Bun target ${target}`);
  return `phantombot-host-${triple}${target.startsWith('bun-windows-') ? '.exe' : ''}`;
}

function git(args: string[], cwd = repoRoot): string {
  return execFileSync('git', args, {cwd, encoding: 'utf8'}).trim();
}

function run(cmd: string, args: string[], cwd: string): void {
  execFileSync(cmd, args, {cwd, stdio: 'inherit', shell: process.platform === 'win32' && cmd === 'bun'});
}

async function latestReleaseTag(): Promise<string> {
  const token = process.env.GH_TOKEN || process.env.GITHUB_TOKEN;
  const headers: Record<string, string> = {accept: 'application/vnd.github+json', 'user-agent': 'phantomyard-ai-build'};
  if(token) headers.authorization = `Bearer ${token}`;
  const response = await fetch(`https://api.github.com/repos/${repo}/releases/latest`, {headers});
  if(!response.ok) throw new Error(`cannot read the latest ${repo} release (HTTP ${response.status})`);
  const release = await response.json() as {tag_name?: string};
  if(!release.tag_name || !/^v\d+\.\d+\.\d+$/.test(release.tag_name)) {
    throw new Error(`the latest ${repo} release is not a phantombot tag (${release.tag_name})`);
  }
  return release.tag_name;
}

export interface Engine {source: 'tree' | 'tag'; tag?: string; commit: string}

export async function resolveEngine(choice = process.env.PHANTOMBOT_HOST_ENGINE || 'tree'): Promise<Engine> {
  if(choice === 'tree') return {source: 'tree', commit: git(['rev-parse', 'HEAD'])};
  const tag = choice === 'latest' ? await latestReleaseTag() : choice;
  if(!/^v\d+\.\d+\.\d+$/.test(tag)) throw new Error(`PHANTOMBOT_HOST_ENGINE must be tree, latest or a vX.Y.Z tag (got ${tag})`);
  git(['fetch', '-q', '--depth', '1', 'origin', `refs/tags/${tag}:refs/tags/${tag}`]);
  return {source: 'tag', tag, commit: git(['rev-parse', `${tag}^{commit}`])};
}

/** A worktree of the tag with this checkout's host files dropped in. */
/**
 * host.ts runs the CLI through `runPhantombotMain` from src/cliMain.ts, which
 * exists only from the S1 front door on. Every older tag has the same CLI as
 * a top-level script in src/index.ts. This is that file, mechanically: the
 * same static imports in the same order (the order matters, see src/index.ts),
 * then the rest of the file as the body of `runPhantombotMain`. Anything it
 * cannot split cleanly is refused, so a tag build never guesses.
 */
export function legacyCliMain(indexSource: string): string {
  const source = indexSource.replace(/^#!.*\n/, '');
  let end = -1;
  for (const m of source.matchAll(/^import\s[\s\S]*?\sfrom\s+(['"])[^'"\n]+\1;?[ \t]*$/gm)) {
    end = m.index! + m[0].length;
  }
  if (end < 0) throw new Error('src/index.ts: no import block to keep');
  const header = source.slice(0, end);
  const body = source.slice(end);
  if (/^\s*(?:import|export)\s/m.test(body)) {
    throw new Error('src/index.ts: an import or export after the CLI body starts; cannot wrap it');
  }
  return `${header}\n\n// Generated by app/host/build.ts from this tag's src/index.ts.\nexport async function runPhantombotMain(): Promise<void> {\n${body}\n}\n`;
}

function tagWorkspace(engine: Engine): string {
  const dir = mkdtempSync(join(tmpdir(), 'phantombot-host-'));
  git(['worktree', 'add', '--detach', dir, engine.commit]);
  rmSync(join(dir, 'app', 'host'), {recursive: true, force: true});
  mkdirSync(join(dir, 'app'), {recursive: true});
  cpSync(hostDir, join(dir, 'app', 'host'), {recursive: true});
  const cliMain = join(dir, 'src', 'cliMain.ts');
  if(!existsSync(cliMain)) {
    // A tag from before the S1 front door (review, Lena: v1.1.546 has none).
    writeFileSync(cliMain, legacyCliMain(readFileSync(join(dir, 'src', 'index.ts'), 'utf8')));
  }
  run('bun', ['install', '--frozen-lockfile'], dir);
  // Bake the version the way phantombot's release does, so the engine reports it.
  const versionFile = join(dir, 'src', 'version.ts');
  const source = readFileSync(versionFile, 'utf8');
  const placeholder = 'export const VERSION = "0.1.0-dev";';
  if(!source.includes(placeholder)) throw new Error('src/version.ts has no VERSION placeholder');
  writeFileSync(versionFile, source.replace(placeholder, `export const VERSION = "${engine.tag!.replace(/^v/, '')}";`));
  return dir;
}

export async function buildHost(target = process.env.PHANTOMBOT_HOST_TARGET || bunTarget()): Promise<string> {
  const engine = await resolveEngine();
  console.log(`phantombot engine: ${engine.tag ?? 'this tree'} (${engine.commit})`);
  const workspace = engine.source === 'tree' ? repoRoot : tagWorkspace(engine);
  try {
    mkdirSync(outDir, {recursive: true});
    const outfile = join(outDir, sidecarFileName(target));
    run('bun', ['build', '--compile', `--target=${target}`, './app/host/host.ts', '--outfile', outfile], workspace);
    if(!existsSync(outfile)) throw new Error(`bun build produced no ${outfile}`);
    // What shipped: a bug report names the engine without reading a workflow log.
    writeFileSync(join(dirname(outfile), 'engine.json'), JSON.stringify({...engine, target}, null, 2) + '\n');
    return outfile;
  } finally {
    if(workspace !== repoRoot) {
      git(['worktree', 'remove', '--force', workspace]);
    }
  }
}

if(import.meta.main) {
  if(process.argv.includes('--resolve')) {
    console.log(JSON.stringify(await resolveEngine()));
  } else {
    console.log(await buildHost());
  }
}
