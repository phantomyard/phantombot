/**
 * Writes phantomyard-update.json, the Tauri static update manifest one
 * phantombot release carries (see src-tauri/src/update.rs for the feed
 * design). release.yml runs it on the signed, renamed assets and re-checks
 * it with `--check`; promote.yml checks it again before a release becomes
 * Stable.
 *
 * Fail closed: every platform must have its asset and its .sig, or there is
 * no manifest. A partial manifest would silently strand a whole platform.
 *
 *   bun app/scripts/updater-manifest.ts <version> <assetDir> <sigDir> > phantomyard-update.json
 *   bun app/scripts/updater-manifest.ts --check <version> <phantomyard-update.json>
 */
import {existsSync, readFileSync} from "node:fs";
import {join} from "node:path";

export const REPO = "phantomyard/phantombot";
/** The manifest's asset name (update.rs MANIFEST_ASSET). */
export const MANIFEST_ASSET = "phantomyard-update.json";

/** Manifest key (update.rs probe_target / the plugin's {os}-{arch}-{bundle}) -> asset suffix. */
export const PLATFORMS: Record<string, string> = {
  "linux-x86_64-deb": "linux-x64.deb",
  "linux-x86_64-appimage": "linux-x64.AppImage",
  "darwin-aarch64-app": "macos-arm64.app.tar.gz",
  "darwin-x86_64-app": "macos-x64.app.tar.gz",
  "windows-x86_64-nsis": "windows-x64.exe",
  "windows-aarch64-nsis": "windows-arm64.exe",
};

const VERSION_RE = /^\d+\.\d+\.\d+$/;

export function assetName(version: string, suffix: string): string {
  return `phantomyard-v${version}-${suffix}`;
}

export function assetUrl(version: string, name: string): string {
  return `https://github.com/${REPO}/releases/download/v${version}/${name}`;
}

export interface Manifest {
  version: string;
  notes: string;
  pub_date: string;
  platforms: Record<string, {url: string; signature: string}>;
}

export function buildManifest(
  version: string,
  readSig: (name: string) => string | null,
  hasAsset: (name: string) => boolean,
  now: Date,
): Manifest {
  if(!VERSION_RE.test(version)) throw new Error(`bad version: ${version}`);
  const platforms: Manifest["platforms"] = {};
  const missing: string[] = [];
  for(const [key, suffix] of Object.entries(PLATFORMS)) {
    const name = assetName(version, suffix);
    const sig = readSig(name)?.trim();
    if(!hasAsset(name) || !sig) {
      missing.push(name);
      continue;
    }
    // A .sig is base64 of a minisign signature file; refuse anything else.
    const decoded = Buffer.from(sig, "base64").toString("utf8");
    if(!decoded.startsWith("untrusted comment:")) throw new Error(`${name}.sig is not a minisign signature`);
    platforms[key] = {url: assetUrl(version, name), signature: sig};
  }
  if(missing.length) throw new Error(`missing asset or signature: ${missing.join(", ")}`);
  return {
    version,
    notes: `Phantomyard Desktop ${version}`,
    pub_date: now.toISOString().replace(/\.\d{3}Z$/, "Z"),
    platforms,
  };
}

/** The promote-time check: the manifest is complete and every URL is this release's own asset. */
export function checkManifest(version: string, manifest: unknown): string[] {
  const errors: string[] = [];
  const m = manifest as Partial<Manifest> | null;
  if(!m || typeof m !== "object") return ["not an object"];
  if(m.version !== version) errors.push(`version ${String(m.version)} != ${version}`);
  const platforms = m.platforms ?? {};
  for(const [key, suffix] of Object.entries(PLATFORMS)) {
    const p = (platforms as Manifest["platforms"])[key];
    if(!p) {
      errors.push(`no ${key}`);
      continue;
    }
    if(p.url !== assetUrl(version, assetName(version, suffix))) errors.push(`${key} url ${p.url}`);
    if(typeof p.signature !== "string" || !p.signature) errors.push(`${key} has no signature`);
  }
  for(const key of Object.keys(platforms)) {
    if(!(key in PLATFORMS)) errors.push(`unexpected platform ${key}`);
  }
  return errors;
}

if(import.meta.main) {
  const args = process.argv.slice(2);
  if(args[0] === "--check") {
    const [, version, file] = args;
    const errors = checkManifest(version, JSON.parse(readFileSync(file, "utf8")));
    if(errors.length) {
      console.error(`${file} is not a complete v${version} Phantomyard manifest:\n  ${errors.join("\n  ")}`);
      process.exit(1);
    }
    console.error(`${file} ok for v${version}`);
  } else {
    const [version, assetDir, sigDir] = args;
    if(!version || !assetDir || !sigDir) {
      console.error("usage: updater-manifest.ts <version> <assetDir> <sigDir>");
      process.exit(2);
    }
    const manifest = buildManifest(
      version,
      (name) => {
        const f = join(sigDir, `${name}.sig`);
        return existsSync(f) ? readFileSync(f, "utf8") : null;
      },
      (name) => existsSync(join(assetDir, name)),
      new Date(),
    );
    process.stdout.write(JSON.stringify(manifest, null, 2) + "\n");
  }
}
