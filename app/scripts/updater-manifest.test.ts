import {describe, expect, test} from "bun:test";
import {assetName, buildManifest, checkManifest, PLATFORMS} from "./updater-manifest";

const SIG = Buffer.from("untrusted comment: signature from tauri secret key\nRUT...\n").toString("base64");
const V = "0.1.12";
const all = () => new Set(Object.values(PLATFORMS).map((s) => assetName(V, s)));
const now = new Date("2026-12-18T12:00:00.123Z");

describe("updater manifest", () => {
  test("covers every shipped platform with this release's own URLs", () => {
    const m = buildManifest(V, () => SIG, (n) => all().has(n), now);
    expect(Object.keys(m.platforms).sort()).toEqual(Object.keys(PLATFORMS).sort());
    expect(m.platforms["windows-aarch64-nsis"].url).toBe(
      "https://github.com/phantomyard/phantombot/releases/download/app-v0.1.12/Phantomyard-Desktop-0.1.12-windows-arm64.exe",
    );
    expect(m.pub_date).toBe("2026-12-18T12:00:00Z");
    expect(checkManifest(V, m)).toEqual([]);
  });

  test("fails closed on a missing asset or signature", () => {
    const gone = assetName(V, PLATFORMS["darwin-x86_64-app"]);
    expect(() => buildManifest(V, () => SIG, (n) => all().has(n) && n !== gone, now)).toThrow(gone);
    expect(() => buildManifest(V, (n) => (n === gone ? null : SIG), (n) => all().has(n), now)).toThrow(gone);
  });

  test("refuses a non-minisign signature and a bad version", () => {
    expect(() => buildManifest(V, () => "bm9wZQ==", () => true, now)).toThrow("not a minisign");
    expect(() => buildManifest("0.1", () => SIG, () => true, now)).toThrow("bad version");
    expect(() => buildManifest("v0.1.12", () => SIG, () => true, now)).toThrow("bad version");
  });

  test("promote check rejects other versions, foreign URLs and gaps", () => {
    const m = buildManifest(V, () => SIG, (n) => all().has(n), now);
    expect(checkManifest("0.1.13", m)[0]).toContain("version");
    const foreign = structuredClone(m);
    foreign.platforms["linux-x86_64-deb"].url = "https://evil.example/x.deb";
    expect(checkManifest(V, foreign).join()).toContain("linux-x86_64-deb url");
    const gap = structuredClone(m);
    delete (gap.platforms as Record<string, unknown>)["darwin-aarch64-app"];
    expect(checkManifest(V, gap)).toEqual(["no darwin-aarch64-app"]);
    const extra = structuredClone(m);
    (extra.platforms as Record<string, unknown>)["linux-x86_64"] = m.platforms["linux-x86_64-deb"];
    expect(checkManifest(V, extra)).toEqual(["unexpected platform linux-x86_64"]);
    expect(checkManifest(V, null)).toEqual(["not an object"]);
  });

  test("manifest keys are the ones update.rs and the plugin look up", () => {
    // update.rs probe_target + the plugin's {os}-{arch}-{bundle_type} names.
    for(const key of Object.keys(PLATFORMS)) {
      expect(key).toMatch(/^(linux|darwin|windows)-(x86_64|aarch64)-(deb|appimage|app|nsis)$/);
    }
  });
});
