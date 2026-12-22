//! The `phantombot` block a phantom publishes in its kind-0 profile
//! (`src/channels/phantomchat/profileInfo.ts`).
//!
//! The PhantomChat app reads this block to tell when a phantom is behind its
//! release ring and to offer a one-tap `/update`:
//!
//! ```text
//! "phantombot": {
//!   "version": "1.1.541",          // the running binary (VERSION)
//!   "channel": "stable",           // its update ring: "stable" | "preview"
//!   "embedded": false,             // true = the app's built-in engine
//!   "principals": ["<64 hex>", …]  // principal_tag() of each principal
//! }
//! ```
//!
//! Principals are published as TAGS, not pubkeys: [`principal_tag`] is sha256
//! over a domain string, the phantom's own pubkey and the principal's. The app
//! can test "am I this phantom's principal?" with its own key, but the profile
//! does not list who runs the phantom in the clear, and a tag from one phantom
//! does not match the same principal's tag on another phantom. The block is
//! republished on every start (kind 0 is replaceable). Unrouted: the native
//! PhantomChat listener publishes this once the transport lands.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// `UpdateChannel`: which release ring a phantom follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Preview,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Preview => "preview",
        }
    }

    /// Narrow an arbitrary string (`asUpdateChannel`, `githubReleases.ts`).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "stable" => Some(UpdateChannel::Stable),
            "preview" => Some(UpdateChannel::Preview),
            _ => None,
        }
    }
}

/// `PhantombotProfileInfo`: the block published under the profile's
/// `phantombot` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhantombotProfileInfo {
    pub version: String,
    pub channel: UpdateChannel,
    pub embedded: bool,
    pub principals: Vec<String>,
}

impl PhantombotProfileInfo {
    /// The JSON block as it goes into the kind-0 profile.
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "channel": self.channel.as_str(),
            "embedded": self.embedded,
            "principals": self.principals,
        })
    }
}

/// Domain separator for principal tags. The PWA hashes the same string.
pub const PRINCIPAL_TAG_DOMAIN: &str = "phantombot-principal-v1";

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// sha256(`phantombot-principal-v1:<botHex>:<principalHex>`) as lowercase hex.
/// Both pubkeys are lowercased first so the tag never depends on casing.
pub fn principal_tag(bot_hex: &str, principal_hex: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "{}:{}:{}",
            PRINCIPAL_TAG_DOMAIN,
            bot_hex.to_lowercase(),
            principal_hex.to_lowercase()
        )
        .as_bytes(),
    );
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

/// Build the block. Principals that are not 64-char hex pubkeys are skipped and
/// duplicates collapse, so a bad allowlist entry can't produce a junk tag. The
/// built-in engine publishes no principals: the app never offers it `/update`.
pub fn build_phantombot_profile_info(
    version: &str,
    channel: UpdateChannel,
    embedded: bool,
    bot_hex: &str,
    principal_hex: &[String],
) -> PhantombotProfileInfo {
    let principals = if embedded {
        Vec::new()
    } else {
        let mut out: Vec<String> = Vec::new();
        for raw in principal_hex {
            let lower = raw.to_lowercase();
            if !is_hex64(&lower) {
                continue;
            }
            let tag = principal_tag(bot_hex, &lower);
            if !out.contains(&tag) {
                out.push(tag);
            }
        }
        out
    };
    PhantombotProfileInfo {
        version: version.to_string(),
        channel,
        embedded,
        principals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOT: &str = "abababababababababababababababababababababababababababababababab";

    fn hex64(c: char) -> String {
        c.to_string().repeat(64)
    }

    #[test]
    fn principal_tag_matches_ts_vector() {
        // Ground truth computed with node's createHash("sha256").
        let p1 = hex64('1');
        let p2 = hex64('c');
        assert_eq!(
            principal_tag(BOT, &p1),
            "acd79c99aff32bdde0f60908126464a3765e743572162cc10c16902acf9a1aa7"
        );
        assert_eq!(
            principal_tag(BOT, &p2),
            "a197d5ab64d1e3b07de315d25c60d743cad12ef9ec7e52abf867b9dc1c6602b2"
        );
    }

    #[test]
    fn principal_tag_lowercases_both_keys() {
        let p1 = hex64('1');
        assert_eq!(
            principal_tag(&BOT.to_uppercase(), &hex64('1')),
            principal_tag(BOT, &p1)
        );
    }

    #[test]
    fn build_skips_non_hex_and_dedupes() {
        let p1 = hex64('1');
        let p2 = hex64('c');
        let input = vec![
            "not-a-pubkey".to_string(),
            p1.clone(),
            hex64('e') + "00", // 66 chars
            p2.to_uppercase(),
            p1.to_uppercase(),
        ];
        let info =
            build_phantombot_profile_info("1.1.541", UpdateChannel::Stable, false, BOT, &input);
        assert_eq!(info.version, "1.1.541");
        assert!(!info.embedded);
        assert_eq!(
            info.principals,
            vec![principal_tag(BOT, &p1), principal_tag(BOT, &p2)]
        );
    }

    #[test]
    fn embedded_publishes_no_principals() {
        let info = build_phantombot_profile_info(
            "1.1.541",
            UpdateChannel::Preview,
            true,
            BOT,
            &[hex64('1')],
        );
        assert!(info.principals.is_empty());
        let json = info.to_json();
        assert_eq!(json["embedded"], json!(true));
        assert_eq!(json["principals"], json!([]));
        assert_eq!(json["channel"], json!("preview"));
        assert_eq!(json["version"], json!("1.1.541"));
    }

    #[test]
    fn to_json_carries_tags() {
        let info = build_phantombot_profile_info(
            "1.1.541",
            UpdateChannel::Stable,
            false,
            BOT,
            &[hex64('1')],
        );
        let json = info.to_json();
        assert_eq!(json["channel"], json!("stable"));
        assert_eq!(json["embedded"], json!(false));
        assert_eq!(
            json["principals"][0],
            json!(principal_tag(BOT, &hex64('1')))
        );
    }

    #[test]
    fn update_channel_parse_and_str() {
        assert_eq!(UpdateChannel::parse("stable"), Some(UpdateChannel::Stable));
        assert_eq!(
            UpdateChannel::parse("preview"),
            Some(UpdateChannel::Preview)
        );
        assert_eq!(UpdateChannel::parse("beta"), None);
        assert_eq!(UpdateChannel::Stable.as_str(), "stable");
        assert_eq!(UpdateChannel::Preview.as_str(), "preview");
    }
}
