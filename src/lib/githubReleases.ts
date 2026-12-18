/**
 * Tiny GitHub Releases client. Used by `phantombot update` to discover
 * the latest released version + the right binary asset for the host arch.
 *
 * No GitHub auth needed because the repo is public; if the API ever rate-
 * limits us (60/h unauth), the active persona's GITHUB_TOKEN is honored for
 * higher caps (vault first, guarded ambient env fallback). If the token is
 * rejected (401) or rate-limited (403) — e.g. a GitHub
 * App installation token scoped to a different org — we transparently
 * retry once without the auth header before failing.
 *
 * Repo coordinates are env-overridable (PHANTOMBOT_UPDATE_REPO=owner/name)
 * so a future repo move can be staged through env without a rebuild.
 */

import type { Config } from "../config.ts";

const DEFAULT_REPO = "phantomyard/phantombot";

/**
 * Which release ring a host follows (#432).
 *
 *   "stable"  — GitHub's `/releases/latest`, which EXCLUDES prereleases by
 *               design. Every merge to main is cut as a prerelease, so a
 *               stable host only moves when a human presses the promote
 *               button (`.github/workflows/promote.yml` flips that same
 *               release to `--prerelease=false --latest`). No rebuild: the
 *               bytes a stable host installs are the exact bytes that soaked
 *               on the preview ring.
 *   "preview" — the `/releases` LIST, newest first, prereleases included.
 *               A preview host therefore picks up every merge to main.
 *
 * Rollback needs no version arithmetic: the updater gates on
 * `release.version === currentVersion` (plain string equality, not `>` — see
 * cli/update.ts), so flipping a bad-preview host back to `stable` installs
 * the current stable even though its number is LOWER.
 */
export type UpdateChannel = "stable" | "preview";

/** Ring a host follows when nothing says otherwise. Fail-closed: stable. */
export const DEFAULT_UPDATE_CHANNEL: UpdateChannel = "stable";

/**
 * Narrow an arbitrary value (TOML key, env var) to an UpdateChannel.
 * Returns undefined for anything else so callers can warn + fall back
 * rather than silently following a ring the operator did not ask for.
 */
export function asUpdateChannel(v: unknown): UpdateChannel | undefined {
  return v === "stable" || v === "preview" ? v : undefined;
}

/**
 * How many releases to pull when resolving the preview ring. The list is
 * newest-first and we only ever want its first non-draft entry, so this is
 * just headroom for a run of drafts — not a page we walk.
 */
const PREVIEW_PAGE_SIZE = 20;

/**
 * The shape of a phantombot engine release tag: `v` + three numeric parts,
 * exactly what release.yml cuts (`v1.1.537`).
 *
 * This repo's release feed is shared. The phantomyard-ai desktop app
 * releases from it too, under `app-v*` tags, so "the newest release" is not
 * automatically a phantombot release. Every resolver of the fleet's update
 * target (this file, promote.yml, app/host/build.ts) accepts ONLY this shape
 * and skips everything else. A non-matching tag is not "a newer version we
 * can't parse"; it is someone else's release.
 */
export const PHANTOMBOT_TAG_RE = /^v\d+\.\d+\.\d+$/;

/** True when `tag` names a phantombot engine release (see PHANTOMBOT_TAG_RE). */
export function isPhantombotReleaseTag(tag: unknown): tag is string {
  return typeof tag === "string" && PHANTOMBOT_TAG_RE.test(tag);
}

/** What kind of host arch the running phantombot needs an asset for. */
export type SupportedArch = "x64" | "arm64";

/**
 * The full release-target tuple — phantombot ships one binary per
 * (platform, arch) pair, named `phantombot-${tag}-${target}` (Windows adds a
 * `.exe` suffix — see releaseAssetName). Currently built: linux-x64,
 * linux-arm64, darwin-arm64, windows-x64, windows-arm64. No darwin-x64
 * because no deploy target uses Intel Mac.
 */
export type SupportedTarget =
  | "linux-x64"
  | "linux-arm64"
  | "darwin-arm64"
  | "windows-x64"
  | "windows-arm64";

/**
 * The release asset filename for a (tag, target). Windows binaries carry a
 * `.exe` suffix (that's how the release workflow uploads them); every other
 * platform is extensionless. Kept as a single helper so the updater's
 * "what asset am I looking for" logic and any future callers agree.
 */
export function releaseAssetName(tag: string, target: SupportedTarget): string {
  const base = `phantombot-${tag}-${target}`;
  return target.startsWith("windows-") ? `${base}.exe` : base;
}

export interface ReleaseAsset {
  name: string;
  url: string;
  size: number;
}

export interface LatestRelease {
  /** Without the leading `v`, e.g. "1.0.43". */
  version: string;
  /** The full tag, e.g. "v1.0.43". */
  tag: string;
  /** ISO timestamp GitHub published the release. */
  publishedAt?: string;
  /** GitHub release body text (release notes). May be empty. */
  body: string;
  /** The binary asset for the requested arch. */
  binary: ReleaseAsset;
  /** The SHA256SUMS file alongside it. */
  checksums: ReleaseAsset;
  /**
   * True when GitHub has this release flagged as a prerelease — i.e. it is
   * on the preview ring and has not been promoted. Always false for a
   * release resolved via the stable channel, because `/releases/latest`
   * cannot return one.
   */
  prerelease: boolean;
}

export type FindLatestResult =
  | { ok: true; release: LatestRelease }
  | { ok: false; error: string };

/**
 * Resolve the newest release on the requested ring, find the binary asset
 * that matches the requested target + the SHA256SUMS file beside it, and
 * return everything `phantombot update` needs to download and verify.
 *
 * Stable hits `/releases/latest` (prereleases excluded by GitHub); preview
 * hits the `/releases` list and takes its first non-draft entry. Both paths
 * share the auth-retry and asset-resolution logic below, so the two rings
 * can never disagree about what "has a usable binary" means.
 */
export async function findLatestRelease(opts: {
  target: SupportedTarget;
  /** Release ring to resolve against. Default: stable. */
  channel?: UpdateChannel;
  /** Override the upstream repo. Default: env var or DEFAULT_REPO. */
  repo?: string;
  /** Active config for persona-scoped token resolution. Loaded when omitted. */
  config?: Config;
  fetchImpl?: typeof fetch;
}): Promise<FindLatestResult> {
  const fetchImpl = opts.fetchImpl ?? fetch;
  const channel = opts.channel ?? DEFAULT_UPDATE_CHANNEL;
  const repo =
    opts.repo ?? process.env.PHANTOMBOT_UPDATE_REPO ?? DEFAULT_REPO;
  // Preview asks for the LIST (newest first, prereleases included); stable
  // asks for the single endpoint that filters prereleases out for us.
  const url =
    channel === "preview"
      ? `https://api.github.com/repos/${repo}/releases?per_page=${PREVIEW_PAGE_SIZE}`
      : `https://api.github.com/repos/${repo}/releases/latest`;

  const token = await resolveGithubToken(opts.config);
  const hadToken = token !== undefined;

  let res: Response;
  try {
    res = await fetchImpl(url, { headers: buildHeaders(hadToken, token) });
  } catch (e) {
    return {
      ok: false,
      error: `network error reaching ${url}: ${(e as Error).message}`,
    };
  }

  // GitHub App installation tokens are scoped to a single org's repos.
  // Using one against a public repo outside that org returns 401 — the
  // token is "valid" but not authorized for this resource. The release
  // endpoint is public, so an unauthenticated retry usually succeeds.
  // We also retry on 403 in case the token itself is rate-limited or
  // suspended while the unauth pool still has budget. See issue #115.
  let retriedUnauth = false;
  if (hadToken && (res.status === 401 || res.status === 403)) {
    try {
      res = await fetchImpl(url, { headers: buildHeaders(false) });
      retriedUnauth = true;
    } catch {
      // Network error on the retry — fall through and report the
      // original status below.
    }
  }

  if (res.status === 403) {
    return {
      ok: false,
      error: retriedUnauth
        ? "GitHub API rate-limited (60/h) even after retrying without GITHUB_TOKEN. Try again later."
        : "GitHub API rate-limited (60/h unauth). Set GITHUB_TOKEN in env to lift the cap.",
    };
  }
  if (res.status === 401) {
    return {
      ok: false,
      error: retriedUnauth
        ? `GitHub API HTTP 401 from ${url} (unauth retry also rejected — unexpected for a public repo)`
        : `GitHub API HTTP 401 from ${url} (token rejected; is GITHUB_TOKEN scoped to a different org?)`,
    };
  }
  if (res.status === 404) {
    return {
      ok: false,
      error: `no releases found at ${repo}. Has the workflow ever produced one?`,
    };
  }
  if (!res.ok) {
    return { ok: false, error: `GitHub API HTTP ${res.status} from ${url}` };
  }

  let payload: unknown;
  try {
    payload = await res.json();
  } catch (e) {
    return {
      ok: false,
      error: `GitHub API returned non-JSON: ${(e as Error).message}`,
    };
  }

  // Preview: pick the newest non-draft PHANTOMBOT entry off the list. A
  // DRAFT has no public assets and no tag on the repo, so installing one is
  // impossible — skip past it rather than failing the whole check. A
  // non-phantombot tag (an `app-v*` desktop-app release) is skipped the same
  // way: it shares this feed but is not ours to install. Prereleases are
  // exactly what we are here for, so they are NOT skipped.
  let body: GithubReleaseResponse;
  if (channel === "preview") {
    if (!Array.isArray(payload)) {
      return {
        ok: false,
        error: `GitHub API returned a non-array release list from ${url}`,
      };
    }
    const releases = payload as GithubReleaseResponse[];
    const candidate = releases.find(
      (r) => r && r.draft !== true && isPhantombotReleaseTag(r.tag_name),
    );
    if (!candidate) {
      return {
        ok: false,
        error:
          releases.length === 0
            ? `no releases found at ${repo}. Has the workflow ever produced one?`
            : `none of the newest ${releases.length} release(s) at ${repo} is a published phantombot release (all drafts or other tags)`,
      };
    }
    body = candidate;
  } else {
    body = payload as GithubReleaseResponse;
    // Stable trusts GitHub's "latest" pointer, which promote.yml sets and
    // which may legitimately point BACKWARDS after a rollback — so we must
    // not second-guess it by walking the list. But if that pointer ever
    // lands on a non-phantombot release (an app release published without
    // `--latest=false`), fail closed: stay on the current binary and say why,
    // rather than install someone else's release or guess a substitute.
    if (
      body &&
      typeof body.tag_name === "string" &&
      !isPhantombotReleaseTag(body.tag_name)
    ) {
      return {
        ok: false,
        error: `the latest release at ${repo} is ${body.tag_name}, not a phantombot release; staying put. Re-run promote.yml to point "latest" back at a phantombot tag`,
      };
    }
  }

  if (typeof body.tag_name !== "string" || !Array.isArray(body.assets)) {
    return {
      ok: false,
      error: "GitHub API response missing tag_name or assets",
    };
  }

  const tag = body.tag_name;
  const version = tag.startsWith("v") ? tag.slice(1) : tag;
  const wantedBinaryName = releaseAssetName(tag, opts.target);
  const binary = body.assets.find((a) => a.name === wantedBinaryName);
  const checksums = body.assets.find((a) => a.name === "SHA256SUMS");

  if (!binary) {
    const have = body.assets.map((a) => a.name).join(", ");
    return {
      ok: false,
      error: `release ${tag} has no asset named ${wantedBinaryName} (have: ${have || "(none)"})`,
    };
  }
  if (!checksums) {
    return {
      ok: false,
      error: `release ${tag} has no SHA256SUMS asset; refusing to install without checksum verification`,
    };
  }

  return {
    ok: true,
    release: {
      version,
      tag,
      publishedAt:
        typeof body.published_at === "string" ? body.published_at : undefined,
      body: typeof body.body === "string" ? body.body : "",
      prerelease: body.prerelease === true,
      binary: {
        name: binary.name,
        url: binary.browser_download_url,
        size: binary.size,
      },
      checksums: {
        name: checksums.name,
        url: checksums.browser_download_url,
        size: checksums.size,
      },
    },
  };
}

/**
 * Map node/bun's process.arch to the suffix the release workflow uses.
 * Returns undefined on architectures we don't ship binaries for, so the
 * CLI can refuse with a clear message instead of trying a missing asset.
 *
 * Kept for tests + back-compat. New code should prefer
 * detectSupportedTarget which also includes the platform.
 */
export function detectSupportedArch(
  procArch: string = process.arch,
): SupportedArch | undefined {
  if (procArch === "x64") return "x64";
  if (procArch === "arm64") return "arm64";
  return undefined;
}

/**
 * Map (process.platform, process.arch) to one of the release-target
 * tuples we actually ship. Returns undefined for combinations the
 * release workflow doesn't build (e.g. darwin-x64, linux-ia32), so
 * `phantombot update` can refuse with a clear message instead of
 * 404-ing on a missing asset.
 *
 * Built targets: linux-x64, linux-arm64, darwin-arm64, windows-x64,
 * windows-arm64.
 */
export function detectSupportedTarget(
  procPlatform: string = process.platform,
  procArch: string = process.arch,
): SupportedTarget | undefined {
  const arch = detectSupportedArch(procArch);
  if (!arch) return undefined;
  if (procPlatform === "linux") return `linux-${arch}` as SupportedTarget;
  if (procPlatform === "darwin" && arch === "arm64") return "darwin-arm64";
  if (procPlatform === "win32") return `windows-${arch}` as SupportedTarget;
  return undefined;
}

/**
 * Resolve release auth like every other internal secret: the active persona's
 * vault first, then an explicit shell/systemd value through the shared guard.
 * Dynamic imports avoid the config -> releases -> config module cycle. A config
 * failure degrades to the public unauthenticated API rather than blocking an
 * update check.
 */
async function resolveGithubToken(
  config?: Config,
): Promise<string | undefined> {
  try {
    const resolved =
      config ?? (await (await import("../config.ts")).loadConfig());
    const { getPersonaSecret } = await import("./vaultSecrets.ts");
    return await getPersonaSecret(resolved, "GITHUB_TOKEN");
  } catch {
    return undefined;
  }
}

/** Build request headers without ever consulting the shared process env. */
function buildHeaders(
  withAuth: boolean,
  token?: string,
): Record<string, string> {
  const headers: Record<string, string> = {
    accept: "application/vnd.github+json",
    "x-github-api-version": "2022-11-28",
  };
  if (withAuth && token) headers.authorization = `Bearer ${token}`;
  return headers;
}

interface GithubReleaseResponse {
  tag_name?: string;
  published_at?: string;
  body?: string;
  /** GitHub's prerelease flag — true until someone presses promote. */
  prerelease?: boolean;
  /** Unpublished draft: no tag, no downloadable assets. Preview skips these. */
  draft?: boolean;
  assets?: Array<{
    name: string;
    browser_download_url: string;
    size: number;
  }>;
}
