/**
 * `engine.harnesses`: which brains this machine can run, for an embedding
 * app's own setup UI.
 *
 * The engine already RUNS a host harness chain (`brain.chain: ["claude"]`),
 * but until now only the CLI wizard could tell whether `claude`, `codex` or
 * `pi` was installed. This exposes the SAME detector the wizard, `doctor` and
 * the daemon use (`resolveHarnessAvailability`, issue #450), so an app never
 * offers a harness the engine would then fail to find, or hides one it would
 * find.
 *
 * Detection only: nothing is stored. Persist the choice with
 * `persona.configure({ brain: { chain: ["claude"] } })`. Signing in belongs to
 * the harness's own CLI (`claude auth login`, `codex login`, `pi`); this does not
 * report sign-in state.
 */

import { execFile } from "node:child_process";
import { EMBEDDED_PI_VERSION } from "../lib/embeddedPi.ts";
import { harnessChildEnv } from "../lib/processGroup.ts";
import type { HarnessInfo } from "./types.ts";

const HOST_HARNESSES = [
  { id: "claude", label: "Claude Code", loginHint: "claude auth login" },
  { id: "codex", label: "Codex", loginHint: "codex login" },
  { id: "pi-host", label: "Pi", loginHint: "pi" },
] as const;

const VERSION_TIMEOUT_MS = 5000;
const MAX_VERSION_CHARS = 120;

/** @internal Test seam: replaces the `--version` spawn. */
export type VersionProbe = (path: string) => Promise<string | undefined>;

let versionProbeForTesting: VersionProbe | undefined;

/** @internal Tests only. Pass undefined to restore the real spawn. */
export function _setHarnessVersionProbeForTesting(p: VersionProbe | undefined): void {
  versionProbeForTesting = p;
}

/**
 * `<bin> --version`, first non-empty line, or undefined. Never inference:
 * `--version` exits in milliseconds and costs nothing. Windows `.cmd`/`.bat`
 * shims cannot be execFile'd without a shell, so they report no version
 * rather than going through one.
 *
 * The probe gets the SAME child PATH a harness launch gets (`harnessChildEnv`):
 * a Dock/launchd PATH lacks the binary's own dir, so an npm/Homebrew CLI with
 * `#!/usr/bin/env node` would be found but could not answer `--version`.
 */
const realVersionProbe: VersionProbe = (path) =>
  new Promise((resolve) => {
    if (/\.(cmd|bat)$/i.test(path)) return resolve(undefined);
    execFile(
      path,
      ["--version"],
      {
        timeout: VERSION_TIMEOUT_MS,
        windowsHide: true,
        env: harnessChildEnv(path, process.env) as NodeJS.ProcessEnv,
      },
      (error, stdout) => {
        if (error) return resolve(undefined);
        const line = stdout
          .split(/\r?\n/)
          .map((l) => l.trim())
          .find((l) => l.length > 0);
        resolve(line ? line.slice(0, MAX_VERSION_CHARS) : undefined);
      },
    );
  });

/**
 * Every brain the engine can run, in menu order: the built-in native engine
 * (always present) then each host harness with whether it was found.
 * `resolve` is the shared detector bound to the loaded config
 * (`resolveHarnessAvailability`), passed in so this module's public
 * declaration names no internal config type.
 */
export async function detectHarnesses(
  resolve: (id: string) => Promise<string | undefined>,
): Promise<HarnessInfo[]> {
  const probe = versionProbeForTesting ?? realVersionProbe;
  const hosts = await Promise.all(
    HOST_HARNESSES.map(async (h): Promise<HarnessInfo> => {
      const found = await resolve(h.id);
      if (!found) {
        return { id: h.id, label: h.label, builtIn: false, found: false, loginHint: h.loginHint };
      }
      const version = await probe(found);
      return {
        id: h.id,
        label: h.label,
        builtIn: false,
        found: true,
        path: found,
        ...(version ? { version } : {}),
        loginHint: h.loginHint,
      };
    }),
  );
  return [
    {
      id: "native",
      label: "Built-in (native)",
      builtIn: true,
      found: true,
      version: `pi ${EMBEDDED_PI_VERSION}`,
    },
    ...hosts,
  ];
}
