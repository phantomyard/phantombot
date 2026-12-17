import {describe, expect, it} from 'bun:test';
import {randomBytes} from 'node:crypto';
import {createKeyCipher, parseHello} from './cipher';

describe('desktop key cipher', () => {
  it('round-trips with the OS keystore key and never stores plain text', () => {
    const cipher = createKeyCipher(randomBytes(32));
    expect(cipher.available()).toBe(true);
    const sealed = cipher.encrypt('sk-or-secret');
    expect(sealed.toString('latin1')).not.toContain('sk-or-secret');
    expect(cipher.decrypt(sealed)).toBe('sk-or-secret');
  });

  it('rejects a tampered blob and a different key', () => {
    const key = randomBytes(32);
    const sealed = createKeyCipher(key).encrypt('k');
    const flipped = Buffer.from(sealed);
    flipped[flipped.length - 1] = flipped[flipped.length - 1]! ^ 1;
    expect(() => createKeyCipher(key).decrypt(flipped)).toThrow();
    expect(() => createKeyCipher(randomBytes(32)).decrypt(sealed)).toThrow();
  });

  it('without a keystore it is unavailable and refuses to encrypt', () => {
    for(const key of [undefined, randomBytes(16)]) {
      const cipher = createKeyCipher(key);
      expect(cipher.available()).toBe(false);
      expect(() => cipher.encrypt('k')).toThrow();
    }
  });

  it('parses the shell hello', () => {
    const key = randomBytes(32);
    expect(parseHello({hello: {appKey: key.toString('base64')}})?.appKey?.equals(key)).toBe(true);
    expect(parseHello({hello: {appKey: null}})).toEqual({appKey: undefined});
    expect(parseHello({hello: {appKey: 'c2hvcnQ='}})).toEqual({appKey: undefined});
    expect(parseHello({id: 1, method: 'info'})).toBeUndefined();
  });
});
