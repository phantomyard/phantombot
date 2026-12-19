import {describe, expect, test} from 'bun:test';
import {execFileSync} from 'node:child_process';
import {readFileSync} from 'node:fs';
import {join, resolve} from 'node:path';

import {legacyCliMain} from './build.ts';

const repoRoot = resolve(import.meta.dir, '..', '..');

describe('legacyCliMain: src/cliMain.ts for tags from before the S1 front door', () => {
  test('keeps the imports in order and wraps the rest as runPhantombotMain', () => {
    const out = legacyCliMain([
      '#!/usr/bin/env bun',
      '/** doc */',
      'import { a } from "./a.ts";',
      'import {',
      '  b,',
      '  type C,',
      '} from "./b.ts";',
      '',
      'if (process.argv[2] === "x") {',
      '  await a();',
      '} else {',
      '  b();',
      '}',
    ].join('\n'));
    expect(out.startsWith('/** doc */\nimport { a } from "./a.ts";\nimport {\n  b,\n  type C,\n} from "./b.ts";')).toBe(true);
    expect(out).toContain('export async function runPhantombotMain(): Promise<void> {');
    expect(out.indexOf('await a();')).toBeGreaterThan(out.indexOf('runPhantombotMain'));
    expect(out.trimEnd().endsWith('}\n}')).toBe(true);
  });

  test('refuses what it cannot split cleanly', () => {
    expect(() => legacyCliMain('await main();\n')).toThrow('no import block');
    expect(() => legacyCliMain('import { a } from "./a.ts";\nawait a();\nexport const x = 1;\n')).toThrow('cannot wrap');
  });

  test('the entry generated for v1.1.546 is the CLI that became cliMain.ts', () => {
    // src/index.ts at the last tag before S1 is today's cliMain.ts body with the
    // shebang, doc and indentation changed; compare the code, not the comments.
    let tagIndex: string;
    try {
      tagIndex = execFileSync('git', ['show', 'v1.1.546:src/index.ts'], {cwd: repoRoot, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore']});
    } catch {
      return; // shallow clone without tags: the tag build in CI is the proof
    }
    const generated = legacyCliMain(tagIndex);
    const code = (s: string) => s
      .replace(/\/\*[\s\S]*?\*\//g, '')
      .replace(/\/\/.*$/gm, '')
      .replace(/\s+/g, '');
    const current = readFileSync(join(repoRoot, 'src', 'cliMain.ts'), 'utf8');
    expect(code(generated).length).toBeGreaterThan(1000);
    // Same tokens; only where the helper function's closing brace sits differs
    // (nested in the generated wrapper, beside it in cliMain.ts).
    expect(code(generated).replace(/}/g, '')).toBe(code(current).replace(/}/g, ''));
  });
});
