// One runner for the three pieces that other programs load as JavaScript and
// that therefore are not Rust: this extension, the OpenCode provider and the
// Pi extension. `globals` lets test files outside this folder run without a
// node_modules of their own.
import { fileURLToPath } from "node:url";

export default {
  root: fileURLToPath(new URL("../..", import.meta.url)),
  test: {
    globals: true,
    include: ["editors/*/tests/**/*.test.ts", "pi-extension/tests/**/*.test.ts"],
  },
};
