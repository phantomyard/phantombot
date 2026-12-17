/*
 * The two vitest helpers bun:test lacks, for tests ported from the Electron
 * app. Kept tiny and test-only.
 */
import {vi} from 'bun:test';

const flush = async(): Promise<void> => {
  for(let i = 0; i < 10; i++) await Promise.resolve();
};

/** Retry `check` until it stops throwing, or rethrow after `timeoutMs`. */
export async function waitFor(check: () => unknown, timeoutMs = 1000): Promise<void> {
  const start = Date.now();
  for(;;) {
    try {
      check();
      return;
    } catch(err) {
      if(Date.now() - start > timeoutMs) throw err;
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
  }
}

/** Fake-timer advance that lets pending promise chains settle on both sides. */
export async function advanceTimersByTimeAsync(ms: number): Promise<void> {
  await flush();
  vi.advanceTimersByTime(ms);
  await flush();
}
