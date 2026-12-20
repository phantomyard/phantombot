import { createHash } from "node:crypto";

/** Dimensions of the mock embedding space (memory.cases.ts). */
export const MOCK_DIMS = 8;

/**
 * A fixed vector per text: sha256 bytes mapped to [-1, 1) in steps of 1/128,
 * so every value is exact in a float32 and reads the same in any engine.
 */
export function mockVector(text: string): number[] {
  const h = createHash("sha256").update(text, "utf8").digest();
  return Array.from({ length: MOCK_DIMS }, (_, i) => (h[i]! - 128) / 128);
}
