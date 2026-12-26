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

use nostr::{Event, EventBuilder, Keys, Kind, Timestamp};

use super::commands::BotCommand;
use super::phantomchat::relay_pool::{OutboundRelayPool, ReadbackTiming};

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

/// The kind-0 metadata content JSON as `publishProfile` builds it:
/// `name`, `display_name`, `bot`, then optional `about`, `commands` (only when
/// non-empty) and `phantombot`, in that order (`JSON.stringify` of an object
/// literal).
pub fn profile_metadata_content(
    name: &str,
    bot: bool,
    about: Option<&str>,
    commands: &[BotCommand],
    phantombot: Option<&PhantombotProfileInfo>,
) -> String {
    let quoted = |s: &str| serde_json::to_string(s).expect("string serialises");
    let mut fields = vec![
        format!("\"name\":{}", quoted(name)),
        format!("\"display_name\":{}", quoted(name)),
        format!("\"bot\":{bot}"),
    ];
    if let Some(about) = about.filter(|text| !text.is_empty()) {
        fields.push(format!("\"about\":{}", quoted(about)));
    }
    if !commands.is_empty() {
        let items: Vec<String> = commands
            .iter()
            .map(|command| {
                format!(
                    "{{\"command\":{},\"description\":{}}}",
                    quoted(command.command),
                    quoted(command.description)
                )
            })
            .collect();
        fields.push(format!("\"commands\":[{}]", items.join(",")));
    }
    if let Some(info) = phantombot {
        let value = serde_json::to_string(info).expect("profile info serialises");
        fields.push(format!("\"phantombot\":{value}"));
    }
    format!("{{{}}}", fields.join(","))
}

/// The full kind-0 content this build publishes for a persona under `name`: startup with
/// its configured principals, and again after a first-use trust commit when
/// the first principal becomes known.
pub fn channel_profile_content(
    name: &str,
    embedded: bool,
    bot_hex: &str,
    update_channel: &str,
    principal_hex: &[String],
) -> String {
    profile_metadata_content(
        name,
        true,
        None,
        super::commands::TELEGRAM_BOT_COMMANDS,
        Some(&build_phantombot_profile_info(&ProfileInfoInput {
            version: crate::version::VERSION,
            channel: update_channel,
            embedded,
            bot_hex,
            principal_hex,
        })),
    )
}

/// Decode a persona channel's `allowed_npubs` to the lowercase hex pubkeys the
/// profile's principal tags are computed from. Malformed entries are skipped.
pub fn allowed_principal_hexes(channel: &serde_json::Value) -> Vec<String> {
    channel["allowed_npubs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter_map(crate::persona::decode_npub_to_hex)
        .collect()
}

/// Display name published in the kind-0 profile: the persona name with its
/// first character upper-cased (`once` in TS: `charAt(0).toUpperCase() + slice(1)`).
pub fn display_name(persona: &str) -> String {
    let mut chars = persona.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The start-up line `run` prints once a kind-0 profile publish succeeds
/// (`src/cli/run.ts`: `published profile '<Name>' (bot, <version>)`), on the
/// first publish and on the republish after a first-use trust commit.
pub fn published_line(persona: &str) -> String {
    format!(
        "  [phantomchat:{persona}] published profile '{}' (bot, {})",
        display_name(persona),
        crate::version::VERSION
    )
}

/// Sign this identity's NIP-01 kind-0 profile event: replaceable, no tags.
pub fn profile_event(keys: &Keys, content: &str, created_at: u64) -> Result<Event, String> {
    EventBuilder::new(Kind::Metadata, content)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .map_err(|error| error.to_string())
}

/// Publish the signed kind-0 profile through a throwaway relay pool and let
/// every relay finish, like TS `publishProfile` → `publishWrap`. Best-effort:
/// no relay accepting is logged, not an error; the pool must still be built.
pub async fn publish_profile(relays: &[String], keys: Keys, content: &str) -> Result<(), String> {
    let created_at = (crate::js::now_ms() / 1000.0).floor() as u64;
    let event = profile_event(&keys, content, created_at)?;
    let event_id = event.id.to_hex();
    let mut pool = OutboundRelayPool::new(relays.to_vec(), keys, ReadbackTiming::default())
        .map_err(|error| format!("{error:?}"))?;
    let result = async {
        let accepted = pool.publish(event).await.map_err(|e| format!("{e:?}"))?;
        let reports = pool.flush().await.map_err(|e| format!("{e:?}"))?;
        if !(accepted || reports.iter().any(|report| !report.accepted.is_empty())) {
            crate::log::emit(
                crate::log::Level::Warn,
                "phantomchat: profile publish failed on all relays",
                &[
                    ("relays", serde_json::json!(relays.len())),
                    ("eventId", serde_json::json!(event_id)),
                ],
            );
        }
        Ok::<(), String>(())
    }
    .await;
    pool.close().await;
    result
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

    #[test]
    fn metadata_content_matches_the_ts_object_literal_order() {
        let info = PhantombotProfileInfo {
            version: "1.1.541".into(),
            channel: "stable".into(),
            embedded: false,
            principals: vec![principal_tag(BOT, PRINCIPAL)],
        };
        let commands = [
            BotCommand {
                command: "help",
                description: "Show \"help\"",
            },
            BotCommand {
                command: "status",
                description: "Show status",
            },
        ];
        let content = profile_metadata_content("Lena", true, None, &commands, Some(&info));
        assert_eq!(
            content,
            format!(
                concat!(
                    r#"{{"name":"Lena","display_name":"Lena","bot":true,"#,
                    r#""commands":[{{"command":"help","description":"Show \"help\""}},"#,
                    r#"{{"command":"status","description":"Show status"}}],"#,
                    r#""phantombot":{{"version":"1.1.541","channel":"stable","embedded":false,"principals":["{}"]}}}}"#
                ),
                principal_tag(BOT, PRINCIPAL)
            )
        );
        // Valid JSON carrying every advertised command.
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["display_name"], "Lena");
        assert_eq!(parsed["bot"], true);
        assert_eq!(parsed["commands"].as_array().unwrap().len(), 2);
        assert!(parsed.get("about").is_none());
    }

    #[test]
    fn metadata_content_omits_empty_about_and_commands_and_honours_bot() {
        let bare = profile_metadata_content("Kai", false, Some(""), &[], None);
        assert_eq!(bare, r#"{"name":"Kai","display_name":"Kai","bot":false}"#);
        let with_about = profile_metadata_content("Kai", true, Some("Planner"), &[], None);
        assert_eq!(
            with_about,
            r#"{"name":"Kai","display_name":"Kai","bot":true,"about":"Planner"}"#
        );
        let full = profile_metadata_content(
            "Kai",
            true,
            None,
            crate::channels::commands::TELEGRAM_BOT_COMMANDS,
            None,
        );
        let parsed: serde_json::Value = serde_json::from_str(&full).unwrap();
        assert_eq!(
            parsed["commands"].as_array().unwrap().len(),
            crate::channels::commands::TELEGRAM_BOT_COMMANDS.len()
        );
    }

    #[test]
    fn profile_event_is_a_signed_tagless_kind_zero() {
        let keys = Keys::generate();
        let content = profile_metadata_content("Lena", true, None, &[], None);
        let event = profile_event(&keys, &content, 1_700_000_000).unwrap();
        assert_eq!(event.kind, Kind::Metadata);
        assert_eq!(event.content, content);
        assert!(event.tags.is_empty());
        assert_eq!(event.created_at.as_secs(), 1_700_000_000);
        assert_eq!(event.pubkey, keys.public_key());
        event.verify().unwrap();
    }

    #[test]
    fn allowed_principal_hexes_skips_malformed_npubs() {
        use nostr::nips::nip19::ToBech32;
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let channel = serde_json::json!({
            "allowed_npubs": [npub, "npub1bad", 42, ""],
            "relay_npubs": [npub],
        });
        assert_eq!(
            allowed_principal_hexes(&channel),
            vec![keys.public_key().to_hex()]
        );
        assert!(allowed_principal_hexes(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn display_name_capitalises_only_the_first_character() {
        assert_eq!(display_name("lena"), "Lena");
        assert_eq!(display_name("kai"), "Kai");
        assert_eq!(display_name("some one"), "Some one");
        assert_eq!(display_name(""), "");
    }

    #[test]
    fn published_line_names_the_display_name_and_build_version() {
        assert_eq!(
            published_line("lena"),
            "  [phantomchat:lena] published profile 'Lena' (bot, 0.1.0-dev)"
        );
        assert_eq!(
            published_line("kai"),
            "  [phantomchat:kai] published profile 'Kai' (bot, 0.1.0-dev)"
        );
    }

    #[test]
    fn channel_profile_content_republishes_the_new_principal_tag() {
        let bot = "aa".repeat(32);
        let principal = "bb".repeat(32);
        let content = channel_profile_content(
            "Kai",
            false,
            &bot,
            "stable",
            std::slice::from_ref(&principal),
        );
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["name"], "Kai");
        assert_eq!(parsed["display_name"], "Kai");
        assert_eq!(parsed["bot"], true);
        assert_eq!(parsed["phantombot"]["channel"], "stable");
        assert_eq!(
            parsed["phantombot"]["principals"],
            serde_json::json!([principal_tag(&bot, &principal)])
        );
        let empty = channel_profile_content("Kai", false, &bot, "stable", &[]);
        let parsed: serde_json::Value = serde_json::from_str(&empty).unwrap();
        assert_eq!(parsed["phantombot"]["principals"], serde_json::json!([]));
    }
}
