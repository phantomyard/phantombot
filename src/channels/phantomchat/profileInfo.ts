/**
 * The `phantombot` block a phantom publishes in its kind-0 profile, so the
 * PhantomChat app can tell when a phantom is behind its release ring and offer
 * a one-tap `/update`.
 *
 *   "phantombot": {
 *     "version": "1.1.541",          // the running binary (VERSION)
 *     "channel": "stable",           // its update ring: "stable" | "preview"
 *     "embedded": false,             // true = the app's built-in engine (no /update)
 *     "principals": ["<64 hex>", …]  // principalTag() of each principal
 *   }
 *
 * The block is republished on every start (kind 0 is replaceable), so after an
 * `/update` the restarted phantom advertises its new version with no extra code.
 * A profile WITHOUT the block comes from a build older than this one.
 *
 * Principals are published as TAGS, not pubkeys: `principalTag(bot, principal)`
 * is sha256 over a domain string, the phantom's own pubkey and the principal's.
 * The app can test "am I this phantom's principal?" with its own key, but the
 * profile does not list who runs the phantom in the clear, and a tag from one
 * phantom does not match the same principal's tag on another phantom.
 */

import { createHash } from "node:crypto";
import type { UpdateChannel } from "../../lib/githubReleases.ts";

export interface PhantombotProfileInfo {
  version: string;
  channel: UpdateChannel;
  embedded: boolean;
  principals: string[];
}

/** Domain separator for principal tags. The PWA hashes the same string. */
export const PRINCIPAL_TAG_DOMAIN = "phantombot-principal-v1";

const HEX64 = /^[0-9a-f]{64}$/;

/**
 * sha256(`phantombot-principal-v1:<botHex>:<principalHex>`) as lowercase hex.
 * Both pubkeys are lowercased first so the tag never depends on casing.
 */
export function principalTag(botHex: string, principalHex: string): string {
  return createHash("sha256")
    .update(`${PRINCIPAL_TAG_DOMAIN}:${botHex.toLowerCase()}:${principalHex.toLowerCase()}`)
    .digest("hex");
}

/**
 * Build the block. Principals that are not 64-char hex pubkeys are skipped and
 * duplicates collapse, so a bad allowlist entry can't produce a junk tag. The
 * built-in engine publishes no principals: the app never offers it `/update`.
 */
export function buildPhantombotProfileInfo(input: {
  version: string;
  channel: UpdateChannel;
  embedded: boolean;
  botHex: string;
  principalHex: readonly string[];
}): PhantombotProfileInfo {
  const principals = input.embedded
    ? []
    : [
        ...new Set(
          input.principalHex
            .map((h) => h.toLowerCase())
            .filter((h) => HEX64.test(h))
            .map((h) => principalTag(input.botHex, h)),
        ),
      ];
  return {
    version: input.version,
    channel: input.channel,
    embedded: input.embedded,
    principals,
  };
}
