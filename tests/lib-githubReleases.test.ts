/**
 * Tests for the GitHub Releases discovery client. Mocked fetch — no
 * network calls.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  asUpdateChannel,
  detectSupportedArch,
  detectSupportedTarget,
  findLatestRelease,
  isPhantombotReleaseTag,
  releaseAssetName,
} from "../src/lib/githubReleases.ts";
import { parseSha256SumsLine } from "../src/lib/binaryUpdate.ts";
import { loadVaultIntoEnv, openPersonaVault } from "../src/lib/vault.ts";
import { _resetVaultTrackingForTesting } from "../src/lib/vaultEnvTracking.ts";

const ENV_NAMES = [
  "PHANTOMBOT_UPDATE_REPO",
  "GITHUB_TOKEN",
  "PHANTOMBOT_CONFIG",
  "PHANTOMBOT_PERSONAS_DIR",
  "PHANTOMBOT_DEFAULT_PERSONA",
  "XDG_CONFIG_HOME",
  "XDG_DATA_HOME",
] as const;
const SAVED_ENV = Object.fromEntries(
  ENV_NAMES.map((name) => [name, process.env[name]]),
);
let workdir: string;

beforeEach(async () => {
  workdir = await mkdtemp(join(tmpdir(), "phantombot-releases-"));
  for (const name of ENV_NAMES) delete process.env[name];
  process.env.PHANTOMBOT_CONFIG = join(workdir, "config.toml");
  process.env.PHANTOMBOT_PERSONAS_DIR = join(workdir, "personas");
  process.env.PHANTOMBOT_DEFAULT_PERSONA = "phantom";
  process.env.XDG_CONFIG_HOME = join(workdir, "xdg-config");
  process.env.XDG_DATA_HOME = join(workdir, "xdg-data");
  _resetVaultTrackingForTesting();
});

afterEach(async () => {
  for (const [k, v] of Object.entries(SAVED_ENV)) {
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  _resetVaultTrackingForTesting();
  await rm(workdir, { recursive: true, force: true });
});

function fakeFetch(
  status: number,
  body: unknown,
  contentType = "application/json",
): typeof fetch {
  return (async () =>
    new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status,
      headers: { "content-type": contentType },
    })) as unknown as typeof fetch;
}

/**
 * Fetch mock that returns different responses based on whether the
 * call carries an `authorization` header. Lets us assert the
 * try-unauth fallback path without race-y call counters.
 */
function authAwareFetch(
  withAuth: { status: number; body: unknown },
  noAuth: { status: number; body: unknown },
): { fetchImpl: typeof fetch; calls: Array<{ hasAuth: boolean }> } {
  const calls: Array<{ hasAuth: boolean }> = [];
  const fetchImpl = (async (
    _url: string | URL | Request,
    init?: { headers?: Record<string, string> },
  ) => {
    const headers = init?.headers ?? {};
    const hasAuth = "authorization" in headers || "Authorization" in headers;
    calls.push({ hasAuth });
    const reply = hasAuth ? withAuth : noAuth;
    return new Response(
      typeof reply.body === "string" ? reply.body : JSON.stringify(reply.body),
      {
        status: reply.status,
        headers: { "content-type": "application/json" },
      },
    );
  }) as unknown as typeof fetch;
  return { fetchImpl, calls };
}

const SAMPLE_RELEASE = {
  tag_name: "v1.0.43",
  published_at: "2026-05-01T00:00:00Z",
  body: "Automated release for PR #43.",
  assets: [
    {
      name: "phantombot-v1.0.43-linux-x64",
      browser_download_url: "https://example/phantombot-v1.0.43-linux-x64",
      size: 101_275_968,
    },
    {
      name: "phantombot-v1.0.43-linux-arm64",
      browser_download_url: "https://example/phantombot-v1.0.43-linux-arm64",
      size: 95_000_000,
    },
    {
      name: "SHA256SUMS",
      browser_download_url: "https://example/SHA256SUMS",
      size: 256,
    },
  ],
};

describe("detectSupportedArch", () => {
  test("x64 maps", () => expect(detectSupportedArch("x64")).toBe("x64"));
  test("arm64 maps", () => expect(detectSupportedArch("arm64")).toBe("arm64"));
  test("ia32 / ppc / etc. → undefined", () => {
    expect(detectSupportedArch("ia32")).toBeUndefined();
    expect(detectSupportedArch("ppc64")).toBeUndefined();
  });
});

describe("detectSupportedTarget", () => {
  test("linux x64/arm64", () => {
    expect(detectSupportedTarget("linux", "x64")).toBe("linux-x64");
    expect(detectSupportedTarget("linux", "arm64")).toBe("linux-arm64");
  });
  test("darwin arm64 only (no intel mac build)", () => {
    expect(detectSupportedTarget("darwin", "arm64")).toBe("darwin-arm64");
    expect(detectSupportedTarget("darwin", "x64")).toBeUndefined();
  });
  test("windows x64/arm64", () => {
    expect(detectSupportedTarget("win32", "x64")).toBe("windows-x64");
    expect(detectSupportedTarget("win32", "arm64")).toBe("windows-arm64");
  });
  test("unsupported platform/arch → undefined", () => {
    expect(detectSupportedTarget("freebsd", "x64")).toBeUndefined();
    expect(detectSupportedTarget("win32", "ia32")).toBeUndefined();
  });
});

describe("releaseAssetName", () => {
  test("POSIX targets are extensionless", () => {
    expect(releaseAssetName("v1.2.3", "linux-x64")).toBe(
      "phantombot-v1.2.3-linux-x64",
    );
    expect(releaseAssetName("v1.2.3", "darwin-arm64")).toBe(
      "phantombot-v1.2.3-darwin-arm64",
    );
  });
  test("windows targets carry the .exe suffix", () => {
    expect(releaseAssetName("v1.2.3", "windows-x64")).toBe(
      "phantombot-v1.2.3-windows-x64.exe",
    );
    expect(releaseAssetName("v1.2.3", "windows-arm64")).toBe(
      "phantombot-v1.2.3-windows-arm64.exe",
    );
  });
});

describe("findLatestRelease", () => {
  test("picks the x64 binary + SHA256SUMS, strips leading v from version", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      fetchImpl: fakeFetch(200, SAMPLE_RELEASE),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.version).toBe("1.0.43");
    expect(r.release.tag).toBe("v1.0.43");
    expect(r.release.publishedAt).toBe("2026-05-01T00:00:00Z");
    expect(r.release.binary.name).toBe("phantombot-v1.0.43-linux-x64");
    expect(r.release.binary.url).toBe(
      "https://example/phantombot-v1.0.43-linux-x64",
    );
    expect(r.release.checksums.name).toBe("SHA256SUMS");
  });

  test("picks the arm64 binary on arm64 host", async () => {
    const r = await findLatestRelease({
      target: "linux-arm64",
      fetchImpl: fakeFetch(200, SAMPLE_RELEASE),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.binary.name).toBe("phantombot-v1.0.43-linux-arm64");
  });

  test("resolves the .exe asset for a windows target", async () => {
    const withWindows = {
      ...SAMPLE_RELEASE,
      assets: [
        ...SAMPLE_RELEASE.assets,
        {
          name: "phantombot-v1.0.43-windows-x64.exe",
          browser_download_url:
            "https://example/phantombot-v1.0.43-windows-x64.exe",
          size: 90_000_000,
        },
      ],
    };
    const r = await findLatestRelease({
      target: "windows-x64",
      fetchImpl: fakeFetch(200, withWindows),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.binary.name).toBe("phantombot-v1.0.43-windows-x64.exe");
    expect(r.release.binary.url).toBe(
      "https://example/phantombot-v1.0.43-windows-x64.exe",
    );
  });

  test("errors when the right-arch asset is absent", async () => {
    const partial = {
      ...SAMPLE_RELEASE,
      assets: SAMPLE_RELEASE.assets.filter((a) => a.name === "SHA256SUMS"),
    };
    const r = await findLatestRelease({
      target: "linux-x64",
      fetchImpl: fakeFetch(200, partial),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("phantombot-v1.0.43-linux-x64");
  });

  test("errors when SHA256SUMS is missing — refuses to run unverified", async () => {
    const noChecksums = {
      ...SAMPLE_RELEASE,
      assets: SAMPLE_RELEASE.assets.filter((a) => a.name !== "SHA256SUMS"),
    };
    const r = await findLatestRelease({
      target: "linux-x64",
      fetchImpl: fakeFetch(200, noChecksums),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("SHA256SUMS");
    expect(r.error).toContain("checksum verification");
  });

  test("403 → rate limit hint mentioning GITHUB_TOKEN", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      fetchImpl: fakeFetch(403, { message: "rate limited" }),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("GITHUB_TOKEN");
  });

  test("404 → 'no releases found' hint", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      fetchImpl: fakeFetch(404, { message: "not found" }),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("no releases");
  });

  test("with token, 401 from auth call retries without auth and succeeds (issue #115)", async () => {
    process.env.GITHUB_TOKEN = "ghs_pretend_app_installation_token";
    const { fetchImpl, calls } = authAwareFetch(
      { status: 401, body: { message: "Bad credentials" } },
      { status: 200, body: SAMPLE_RELEASE },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.version).toBe("1.0.43");
    expect(calls).toEqual([{ hasAuth: true }, { hasAuth: false }]);
  });

  test("with token, 403 from auth call retries without auth and succeeds", async () => {
    process.env.GITHUB_TOKEN = "ghs_pretend_token";
    const { fetchImpl, calls } = authAwareFetch(
      { status: 403, body: { message: "rate limited" } },
      { status: 200, body: SAMPLE_RELEASE },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(true);
    expect(calls.map((c) => c.hasAuth)).toEqual([true, false]);
  });

  test("with token, 401 then unauth also 403 → rate-limit-after-retry error", async () => {
    process.env.GITHUB_TOKEN = "ghs_pretend_token";
    const { fetchImpl } = authAwareFetch(
      { status: 401, body: { message: "Bad credentials" } },
      { status: 403, body: { message: "rate limited" } },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("even after retrying without GITHUB_TOKEN");
  });

  test("with token, 401 then unauth also 401 → labelled as unexpected", async () => {
    process.env.GITHUB_TOKEN = "ghs_pretend_token";
    const { fetchImpl } = authAwareFetch(
      { status: 401, body: { message: "Bad credentials" } },
      { status: 401, body: { message: "Bad credentials" } },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("unauth retry also rejected");
  });

  test("without token, 401 → single call, no fallback, 401 error", async () => {
    // Both branches of the mock return 401 so we can prove that the
    // no-token path makes exactly one call (no retry attempted).
    const { fetchImpl, calls } = authAwareFetch(
      { status: 401, body: { message: "Bad credentials" } },
      { status: 401, body: { message: "Bad credentials" } },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("401");
    expect(calls).toEqual([{ hasAuth: false }]);
  });

  test("uses the startup persona vault token with no environment copy", async () => {
    const dir = join(process.env.PHANTOMBOT_PERSONAS_DIR!, "phantom");
    await mkdir(dir, { recursive: true });
    const vault = await openPersonaVault(dir);
    try {
      vault.set("GITHUB_TOKEN", "ghs_vault_only_token");
    } finally {
      vault.close();
    }
    await loadVaultIntoEnv(dir);
    expect(process.env.GITHUB_TOKEN).toBe("ghs_vault_only_token");
    delete process.env.GITHUB_TOKEN;

    let authorization: string | undefined;
    const fetchImpl = (async (
      _url: string | URL | Request,
      init?: { headers?: Record<string, string> },
    ) => {
      authorization = init?.headers?.authorization;
      return new Response(JSON.stringify(SAMPLE_RELEASE), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as unknown as typeof fetch;
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(true);
    expect(process.env.GITHUB_TOKEN).toBeUndefined();
    expect(authorization).toBe("Bearer ghs_vault_only_token");
  });

  test("with token, successful first call does not retry", async () => {
    process.env.GITHUB_TOKEN = "ghs_pretend_token";
    const { fetchImpl, calls } = authAwareFetch(
      { status: 200, body: SAMPLE_RELEASE },
      { status: 500, body: { message: "should never be called" } },
    );
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(true);
    expect(calls).toEqual([{ hasAuth: true }]);
  });

  test("PHANTOMBOT_UPDATE_REPO env var overrides repo", async () => {
    process.env.PHANTOMBOT_UPDATE_REPO = "fakeorg/fakerepo";
    let seenUrl: string | undefined;
    const recordingFetch = (async (url: string | URL | Request) => {
      seenUrl = String(url);
      return new Response(JSON.stringify(SAMPLE_RELEASE), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as unknown as typeof fetch;
    await findLatestRelease({ target: "linux-x64", fetchImpl: recordingFetch });
    expect(seenUrl).toContain("fakeorg/fakerepo");
  });
});

/**
 * Release rings (#432). A stable host resolves `/releases/latest` — which
 * GitHub filters prereleases out of — while a preview host resolves the
 * `/releases` LIST and takes its newest non-draft entry.
 */
describe("findLatestRelease — release channels", () => {
  /** A prerelease as release.yml now cuts it. */
  const PRERELEASE = {
    ...SAMPLE_RELEASE,
    tag_name: "v1.1.291",
    prerelease: true,
    assets: SAMPLE_RELEASE.assets.map((a) => ({
      ...a,
      name: a.name.replace("v1.0.43", "v1.1.291"),
    })),
  };
  /** A promoted release: same shape, prerelease flag cleared. */
  const PROMOTED = { ...SAMPLE_RELEASE, prerelease: false };

  function recordingFetch(body: unknown): {
    fetchImpl: typeof fetch;
    urls: string[];
  } {
    const urls: string[] = [];
    const fetchImpl = (async (url: string | URL | Request) => {
      urls.push(String(url));
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as unknown as typeof fetch;
    return { fetchImpl, urls };
  }

  test("default channel is stable and hits /releases/latest", async () => {
    const { fetchImpl, urls } = recordingFetch(PROMOTED);
    const r = await findLatestRelease({ target: "linux-x64", fetchImpl });
    expect(r.ok).toBe(true);
    expect(urls[0]).toContain("/releases/latest");
    expect(urls[0]).not.toContain("per_page");
  });

  test("stable channel reports prerelease:false even without the field", async () => {
    // /releases/latest cannot return a prerelease, so absence of the flag
    // must read as "not a prerelease", never as undefined leaking out.
    const { fetchImpl } = recordingFetch(SAMPLE_RELEASE);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "stable",
      fetchImpl,
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.prerelease).toBe(false);
  });

  test("preview channel hits the releases LIST, not /releases/latest", async () => {
    const { fetchImpl, urls } = recordingFetch([PRERELEASE]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(urls[0]).toContain("/releases?per_page=");
    expect(urls[0]).not.toContain("/releases/latest");
    expect(r.release.version).toBe("1.1.291");
    expect(r.release.prerelease).toBe(true);
    expect(r.release.binary.name).toBe("phantombot-v1.1.291-linux-x64");
  });

  test("preview takes the NEWEST entry — the list is already newest-first", async () => {
    const { fetchImpl } = recordingFetch([PRERELEASE, PROMOTED]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.1.291");
  });

  test("preview skips drafts — they have no public assets to install", async () => {
    const draft = { ...PRERELEASE, tag_name: "v1.1.292", draft: true };
    const { fetchImpl } = recordingFetch([draft, PRERELEASE]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.1.291");
  });

  test("preview accepts an already-promoted release as newest", async () => {
    // Right after a promotion the newest entry is no longer a prerelease.
    // A preview host must still install it, not skip past it looking for
    // one — otherwise promotion would strand the preview ring behind.
    const { fetchImpl } = recordingFetch([PROMOTED]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.0.43");
    expect(r.release.prerelease).toBe(false);
  });

  test("preview errors on an empty release list", async () => {
    const { fetchImpl } = recordingFetch([]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("no releases found");
  });

  test("preview errors when every candidate is a draft", async () => {
    const { fetchImpl } = recordingFetch([{ ...PRERELEASE, draft: true }]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("drafts");
  });

  test("preview errors when the API returns an object instead of a list", async () => {
    const { fetchImpl } = recordingFetch(PRERELEASE);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("non-array");
  });

  test("preview enforces the same asset requirements as stable", async () => {
    const noChecksums = {
      ...PRERELEASE,
      assets: PRERELEASE.assets.filter((a) => a.name !== "SHA256SUMS"),
    };
    const { fetchImpl } = recordingFetch([noChecksums]);
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl,
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("SHA256SUMS");
  });
});

describe("findLatestRelease — shared feed with app-v* releases", () => {
  /** A published phantomyard-ai desktop release, as app-release.yml would cut it. */
  const APP_RELEASE = {
    tag_name: "app-v0.1.7",
    published_at: "2026-12-18T00:00:00Z",
    body: "phantomyard-ai",
    prerelease: false,
    draft: false,
    assets: [
      { name: "Phantomyard_0.1.7_x64-setup.exe", browser_download_url: "x", size: 1 },
      { name: "SHA256SUMS", browser_download_url: "x", size: 1 },
    ],
  };
  const ENGINE = { ...SAMPLE_RELEASE, prerelease: true };

  function listFetch(body: unknown): typeof fetch {
    return fakeFetch(200, body);
  }

  test("preview skips a newer published app-v* release and installs the engine", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl: listFetch([APP_RELEASE, { ...APP_RELEASE, prerelease: true }, ENGINE]),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.0.43");
  });

  test("preview skips the app's update-feed pointer releases (app-feed-*)", async () => {
    const feed = (ring: string) => ({
      ...APP_RELEASE,
      tag_name: `app-feed-${ring}`,
      prerelease: true,
      assets: [{ name: "latest.json", browser_download_url: "x", size: 1 }],
    });
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl: listFetch([feed("preview"), feed("stable"), ENGINE]),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.0.43");
  });

  test("preview with only app releases in the window fails instead of installing one", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "preview",
      fetchImpl: listFetch([APP_RELEASE]),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("phantombot release");
  });

  test("stable fails closed when 'latest' points at an app release", async () => {
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "stable",
      fetchImpl: listFetch(APP_RELEASE),
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toContain("app-v0.1.7");
    expect(r.error).toContain("not a phantombot release");
  });

  test("stable still follows 'latest' backwards after a rollback", async () => {
    const older = {
      ...SAMPLE_RELEASE,
      tag_name: "v1.0.42",
      assets: SAMPLE_RELEASE.assets.map((a) => ({
        ...a,
        name: a.name.replace("v1.0.43", "v1.0.42"),
      })),
    };
    const r = await findLatestRelease({
      target: "linux-x64",
      channel: "stable",
      fetchImpl: listFetch(older),
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.release.tag).toBe("v1.0.42");
  });
});

describe("findLatestRelease — a unified phantombot + Phantomyard release", () => {
  // release.yml ships both products in ONE vX.Y.Z release. The desktop files
  // are listed FIRST here so a resolver that took "the first matching-ish
  // asset" (prefix, suffix or substring) would pick one of them.
  const TAG = "v1.1.560";
  const DESKTOP = [
    "phantomyard-update.json",
    `phantomyard-${TAG}-linux-x64.deb`,
    `phantomyard-${TAG}-linux-x64.AppImage`,
    `phantomyard-${TAG}-macos-arm64.dmg`,
    `phantomyard-${TAG}-macos-arm64.app.tar.gz`,
    `phantomyard-${TAG}-macos-x64.dmg`,
    `phantomyard-${TAG}-macos-x64.app.tar.gz`,
    `phantomyard-${TAG}-windows-x64.exe`,
    `phantomyard-${TAG}-windows-arm64.exe`,
  ];
  // Every target the resolver serves (darwin-x64 is built but not resolved).
  const TARGETS = [
    "linux-x64",
    "linux-arm64",
    "darwin-arm64",
    "windows-x64",
    "windows-arm64",
  ] as const;
  const UNIFIED = {
    tag_name: TAG,
    published_at: "2026-12-19T00:00:00Z",
    body: "phantombot + Phantomyard Desktop",
    prerelease: true,
    draft: false,
    assets: [
      ...DESKTOP,
      ...TARGETS.map((t) => releaseAssetName(TAG, t)),
      `phantombot-${TAG}-darwin-x64`,
      "SHA256SUMS",
    ].map((name) => ({ name, browser_download_url: `https://example/${name}`, size: 1 })),
  };

  for (const channel of ["preview", "stable"] as const) {
    for (const target of TARGETS) {
      test(`${channel} ${target} gets the phantombot binary, never a desktop file`, async () => {
        const r = await findLatestRelease({
          target,
          channel,
          fetchImpl: fakeFetch(200, channel === "preview" ? [UNIFIED] : UNIFIED),
        });
        expect(r.ok).toBe(true);
        if (!r.ok) return;
        expect(r.release.tag).toBe(TAG);
        expect(r.release.binary.name).toBe(releaseAssetName(TAG, target));
        expect(r.release.binary.name.startsWith("phantombot-")).toBe(true);
        expect(r.release.checksums.name).toBe("SHA256SUMS");
      });
    }
  }

  test("the combined SHA256SUMS still yields each phantombot binary's own digest", () => {
    const names = UNIFIED.assets.map((a) => a.name).filter((n) => n !== "SHA256SUMS");
    const digest = (i: number) => i.toString(16).padStart(64, "0");
    const sums = names.map((n, i) => `${digest(i)}  ${n}`).join("\n") + "\n";
    for (const target of TARGETS) {
      const name = releaseAssetName(TAG, target);
      expect(parseSha256SumsLine(sums, name)).toBe(digest(names.indexOf(name)));
    }
  });
});

describe("isPhantombotReleaseTag", () => {
  test("accepts exactly vMAJOR.MINOR.PATCH", () => {
    for (const t of ["v1.1.537", "v0.0.1", "v10.20.300"]) {
      expect(isPhantombotReleaseTag(t)).toBe(true);
    }
  });
  test("rejects app tags, prefixes, suffixes and non-strings", () => {
    for (const t of [
      "app-v0.1.7",
      "app-v1.1.537",
      "app-feed-stable",
      "app-feed-preview",
      "1.1.537",
      "v1.1",
      "v1.1.537-rc1",
      "v1.1.537\n",
      "xv1.1.537",
      "phantomchat-v1.1.156",
      "",
      undefined,
      null,
      42,
    ]) {
      expect(isPhantombotReleaseTag(t)).toBe(false);
    }
  });
});

describe("asUpdateChannel", () => {
  test("accepts exactly the two ring names", () => {
    expect(asUpdateChannel("stable")).toBe("stable");
    expect(asUpdateChannel("preview")).toBe("preview");
  });
  test("rejects everything else so callers can fail closed", () => {
    expect(asUpdateChannel("prevew")).toBeUndefined();
    expect(asUpdateChannel("PREVIEW")).toBeUndefined();
    expect(asUpdateChannel(true)).toBeUndefined();
    expect(asUpdateChannel("")).toBeUndefined();
    expect(asUpdateChannel(undefined)).toBeUndefined();
  });
});
