//! The `phantombot` block a phantom publishes in its kind-0 profile
//! (`src/channels/phantomchat/profileInfo.ts`).
//!
//! The PhantomChat app reads this block to tell when a phantom is behind its
//! release ring and offer a one-tap `/update`:
//!
//!   "phantombot": {
//!     "version": "1.1.541",
//!     "channel": "stable",            // "stable" | "preview"
//!     "embedded": false,              // built-in engine: no `/update`
//!     "principals": ["<64 hex>", …]   // principalTag() of each principal
//!   }
//!
//! Principals are published as TAGS, not pubkeys: `principal_tag(bot, principal)`
//! is sha256 over a domain string, the phantom's own pubkey and the principal's,
//! so the app can test "am I this phantom's principal?" without the profile
//! listing who runs the phantom in the clear.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Domain separator for principal tags. The PWA hashes the same string.
pub const PRINCIPAL_TAG_DOMAIN: &str = "phantombot-principal-v1";

/// sha256(`phantombot-principal-v1:<botHex>:<principalHex>`) as lowercase hex.
/// Both pubkeys are lowercased first so the tag never depends on casing.
pub fn principal_tag(bot_hex: &str, principal_hex: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "{PRINCIPAL_TAG_DOMAIN}:{}:{}",
            bot_hex.to_lowercase(),
            principal_hex.to_lowercase()
        )
        .as_bytes(),
    );
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A 64-char lowercase hex pubkey (`HEX64` in the TS module).
fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The `phantombot` block as published in the kind-0 profile content.
/// Field order matches `JSON.stringify` of the TS object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhantombotProfileInfo {
    pub version: String,
    /// `UpdateChannel`: "stable" | "preview".
    pub channel: String,
    pub embedded: bool,
    pub principals: Vec<String>,
}

/// Input for [`build_phantombot_profile_info`].
pub struct ProfileInfoInput<'a> {
    pub version: &'a str,
    pub channel: &'a str,
    pub embedded: bool,
    pub bot_hex: &'a str,
    pub principal_hex: &'a [String],
}

/// Build the block. Principals that are not 64-char hex pubkeys are skipped and
/// duplicates collapse (first occurrence wins, like a JS `Set`), so a bad
/// allowlist entry can't produce a junk tag. The built-in engine publishes no
/// principals: the app never offers it `/update`.
pub fn build_phantombot_profile_info(input: &ProfileInfoInput) -> PhantombotProfileInfo {
    let principals = if input.embedded {
        Vec::new()
    } else {
        let mut tags: Vec<String> = Vec::new();
        for principal in input.principal_hex {
            let lower = principal.to_lowercase();
            if !is_hex64(&lower) {
                continue;
            }
            let tag = principal_tag(input.bot_hex, &lower);
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        tags
    };
    PhantombotProfileInfo {
        version: input.version.to_string(),
        channel: input.channel.to_string(),
        embedded: input.embedded,
        principals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PRINCIPAL: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn principal_tag_is_sha256_over_the_pinned_domain_string() {
        // The PhantomChat app hashes this exact string: changing it breaks the pill.
        assert_eq!(PRINCIPAL_TAG_DOMAIN, "phantombot-principal-v1");
        // Pinned vector, shared with phantomchat's phantom-update test.
        assert_eq!(
            principal_tag(BOT, PRINCIPAL),
            "e9ec79c428f250ea029f18bd4edb9c61e5a77912d6b63e3fbd2c583fd8ca7dc1"
        );
        assert_eq!(
            principal_tag(&BOT.to_uppercase(), &PRINCIPAL.to_uppercase()),
            principal_tag(BOT, PRINCIPAL)
        );
    }

    #[test]
    fn a_tag_is_bound_to_its_phantom() {
        let other_bot = "c".repeat(64);
        assert_ne!(
            principal_tag(BOT, PRINCIPAL),
            principal_tag(&other_bot, PRINCIPAL)
        );
    }

    #[test]
    fn never_publishes_a_principal_pubkey_in_the_clear() {
        let info = build_phantombot_profile_info(&ProfileInfoInput {
            version: "1.1.541",
            channel: "stable",
            embedded: false,
            bot_hex: BOT,
            principal_hex: &[PRINCIPAL.to_string()],
        });
        assert_eq!(
            info,
            PhantombotProfileInfo {
                version: "1.1.541".to_string(),
                channel: "stable".to_string(),
                embedded: false,
                principals: vec![principal_tag(BOT, PRINCIPAL)],
            }
        );
        assert!(!serde_json::to_string(&info).unwrap().contains(PRINCIPAL));
    }

    #[test]
    fn skips_non_hex_principals_and_collapses_duplicates() {
        let info = build_phantombot_profile_info(&ProfileInfoInput {
            version: "1.1.541",
            channel: "preview",
            embedded: false,
            bot_hex: BOT,
            principal_hex: &[
                PRINCIPAL.to_string(),
                PRINCIPAL.to_uppercase(),
                "npub1notahex".to_string(),
                String::new(),
            ],
        });
        assert_eq!(info.principals, vec![principal_tag(BOT, PRINCIPAL)]);
    }

    #[test]
    fn the_builtin_engine_publishes_no_principals() {
        let info = build_phantombot_profile_info(&ProfileInfoInput {
            version: "1.1.541",
            channel: "stable",
            embedded: true,
            bot_hex: BOT,
            principal_hex: &[PRINCIPAL.to_string()],
        });
        assert!(info.embedded);
        assert!(info.principals.is_empty());
    }

    #[test]
    fn serialises_in_the_ts_field_order() {
        let info = build_phantombot_profile_info(&ProfileInfoInput {
            version: "1.1.541",
            channel: "stable",
            embedded: false,
            bot_hex: BOT,
            principal_hex: &[PRINCIPAL.to_string()],
        });
        assert_eq!(
            serde_json::to_string(&info).unwrap(),
            format!(
                r#"{{"version":"1.1.541","channel":"stable","embedded":false,"principals":["{}"]}}"#,
                principal_tag(BOT, PRINCIPAL)
            )
        );
    }
}
