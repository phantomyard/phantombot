import {describe, expect, it} from 'bun:test';
import {hostRole} from './role';

describe('host role', () => {
  it('keeps the app protocol and the probe exactly as host.rs and CI call them', () => {
    expect(hostRole(['--root', '/r', '--data', '/d'])).toBe('serve');
    expect(hostRole(['--version'])).toBe('probe');
    expect(hostRole(['__pi', '--mode', 'rpc'])).toBe('pi');
  });

  it('sends everything else to the phantombot CLI', () => {
    expect(hostRole([])).toBe('cli');
    expect(hostRole(['ask', 'hi'])).toBe('cli');
    expect(hostRole(['task', 'list'])).toBe('cli');
    expect(hostRole(['--help'])).toBe('cli');
    // The CLI's own version flag, with company, is the CLI's.
    expect(hostRole(['ask', '--version'])).toBe('cli');
    // Internal re-execs the CLI makes of its own binary.
    expect(hostRole(['__sandbox_run', 'a', 'b'])).toBe('cli');
    // --root anywhere but first is not the app talking.
    expect(hostRole(['ask', '--root', '/x'])).toBe('cli');
  });

  it('refuses the commands that would replace or register this binary', () => {
    expect(hostRole(['update'])).toBe('blocked');
    expect(hostRole(['update', '--check'])).toBe('blocked');
    expect(hostRole(['install'])).toBe('blocked');
    expect(hostRole(['uninstall', '--yes'])).toBe('blocked');
    // Help about them is harmless.
    expect(hostRole(['update', '--help'])).toBe('cli');
    // A prompt that happens to say 'update' is not the command.
    expect(hostRole(['ask', 'update'])).toBe('cli');
  });
});
