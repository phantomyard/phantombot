/*
 * The KeyCipher the desktop settings encrypt their API keys with.
 *
 * Electron used safeStorage: a key held by the OS keystore, encryption done
 * in-process. The Tauri shell keeps the same split. It owns a random 32-byte
 * app key in the OS keystore (macOS Keychain, Windows Credential Manager,
 * Linux Secret Service) and hands it to this host once, on stdin, never on
 * argv or in the environment. With no keystore (a Linux session without a
 * Secret Service) there is no key, and `available()` is false: the settings
 * then refuse to store a key at all, as Electron did for `basic_text`.
 *
 * Format: 0x01 | 12-byte IV | AES-256-GCM ciphertext | 16-byte tag.
 */
import {createCipheriv, createDecipheriv, randomBytes} from 'node:crypto';
import type {KeyCipher} from './desktop/decisionModel';

const VERSION = 1;
const IV_BYTES = 12;
const TAG_BYTES = 16;

export function createKeyCipher(appKey: Buffer | undefined): KeyCipher {
  const key = appKey && appKey.length === 32 ? appKey : undefined;
  return {
    available: () => !!key,
    encrypt(plain: string): Buffer {
      if(!key) throw new Error('no OS keystore: keys are not stored');
      const iv = randomBytes(IV_BYTES);
      const cipher = createCipheriv('aes-256-gcm', key, iv);
      const body = Buffer.concat([cipher.update(plain, 'utf8'), cipher.final()]);
      return Buffer.concat([Buffer.from([VERSION]), iv, body, cipher.getAuthTag()]);
    },
    decrypt(encrypted: Buffer): string {
      if(!key) throw new Error('no OS keystore: keys are not stored');
      if(encrypted.length < 1 + IV_BYTES + TAG_BYTES || encrypted[0] !== VERSION) {
        throw new Error('unrecognised encrypted key');
      }
      const iv = encrypted.subarray(1, 1 + IV_BYTES);
      const tag = encrypted.subarray(encrypted.length - TAG_BYTES);
      const body = encrypted.subarray(1 + IV_BYTES, encrypted.length - TAG_BYTES);
      const decipher = createDecipheriv('aes-256-gcm', key, iv);
      decipher.setAuthTag(tag);
      return Buffer.concat([decipher.update(body), decipher.final()]).toString('utf8');
    }
  };
}

/** The first stdin line the shell sends: `{"hello":{"appKey":"<base64>"|null}}`. */
export function parseHello(value: unknown): {appKey: Buffer | undefined} | undefined {
  if(!value || typeof value !== 'object' || !('hello' in value)) return undefined;
  const hello = (value as {hello: unknown}).hello;
  const raw = hello && typeof hello === 'object' ? (hello as {appKey?: unknown}).appKey : undefined;
  if(typeof raw !== 'string') return {appKey: undefined};
  const key = Buffer.from(raw, 'base64');
  return {appKey: key.length === 32 ? key : undefined};
}
