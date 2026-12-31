//! Inbound PhantomChat envelope parsing (`src/channels/phantomchat/channel.ts`).
//!
//! The PWA wraps every message in the same typed JSON envelope. This module
//! turns a rumor's decrypted content into what the daemon needs to route it:
//! plain NIP-17 text, a text envelope, a Blossom media descriptor (DM
//! `content` JSON string or group `fileMetadata` object), a delete-for-everyone
//! notice, or nothing this pipeline handles.
//!
//! `type` values the daemon drops (presence, unknown types, malformed media)
//! stay [`Envelope::Ignored`] so a body that is not ours can never fall through
//! to the plain-text path.

use serde_json::Value;

/// Envelope `type` values that carry a Blossom file rather than plain text.
pub const MEDIA_ENVELOPE_TYPES: [&str; 5] = ["voice", "image", "video", "gif", "file"];

/// Cap on the sender-supplied mirror list, bounding fetch fan-out (`#88`).
pub const MAX_MEDIA_MIRRORS: usize = 8;
/// Delete-for-everyone carries at most this many ids, each at most this long.
pub const MAX_DELETE_IDS: usize = 200;
pub const MAX_DELETE_ID_LEN: usize = 256;

/// What the PWA's media kinds mean to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Voice,
    Image,
    Video,
    File,
}

/// A Blossom attachment descriptor (`msg.media` in the TS server).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaDescriptor {
    pub kind: MediaKind,
    pub url: String,
    pub sha256: String,
    pub key_hex: String,
    pub iv_hex: String,
    pub mime_type: String,
    pub duration_s: Option<f64>,
    pub size: Option<f64>,
    /// `https://` mirrors, trailing slashes stripped, at most
    /// [`MAX_MEDIA_MIRRORS`].
    pub servers: Vec<String>,
}

/// One encrypted rumor's content as the channel sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum Envelope {
    /// Standard NIP-17: the rumor content is the message text itself.
    Plain(String),
    /// The legacy text envelope with a string `content`.
    Text { content: String, id: Option<String> },
    /// A Blossom file; `caption` is `msg.text` (empty for a bare voice note)
    /// and `id` the app message id (absent when the envelope has none, so the
    /// caller falls back to the rumor id).
    Media {
        media: MediaDescriptor,
        caption: String,
        id: Option<String>,
    },
    /// Delete-for-everyone: the sender's own message ids to redact.
    Delete { message_ids: Vec<String> },
    /// Presence, other non-chat types, or a malformed media envelope.
    Ignored,
}

fn envelope_id(envelope: &Value) -> Option<String> {
    envelope["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn media_kind(raw: &str) -> MediaKind {
    match raw {
        "voice" => MediaKind::Voice,
        "image" => MediaKind::Image,
        "video" => MediaKind::Video,
        _ => MediaKind::File,
    }
}

/// `fm.servers` (canonical) or the older `fm.mirrors`, `https://` only,
/// trailing slashes stripped, capped at [`MAX_MEDIA_MIRRORS`].
fn media_servers(file_metadata: &Value) -> Vec<String> {
    let raw = file_metadata
        .get("servers")
        .filter(|value| value.is_array())
        .or_else(|| {
            file_metadata
                .get("mirrors")
                .filter(|value| value.is_array())
        });
    raw.and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter(|url| url.starts_with("https://"))
                .map(|url| url.trim_end_matches('/').to_owned())
                .take(MAX_MEDIA_MIRRORS)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_media(envelope: &Value) -> Option<(MediaDescriptor, String)> {
    let kind_type = envelope["type"].as_str()?;
    let mut caption = String::new();
    let file_metadata: Option<Value> = if envelope.get("fileMetadata").is_some_and(Value::is_object)
    {
        // Group shape: metadata object, caption in `content`.
        if let Some(content) = envelope["content"].as_str() {
            caption = content.to_owned();
        }
        envelope.get("fileMetadata").cloned()
    } else if let Some(content) = envelope["content"].as_str() {
        // DM shape: `content` is the metadata JSON string, `caption` rides in it.
        let parsed = serde_json::from_str::<Value>(content).ok();
        if let Some(fm) = parsed.as_ref().filter(|value| value.is_object()) {
            if let Some(text) = fm["caption"].as_str() {
                caption = text.to_owned();
            }
        }
        parsed
    } else {
        None
    };
    let fm = file_metadata?;
    let url = fm["url"].as_str()?.to_owned();
    let sha256 = fm["sha256"].as_str()?.to_owned();
    let key_hex = fm["keyHex"]
        .as_str()
        .or_else(|| fm["key"].as_str())?
        .to_owned();
    let iv_hex = fm["ivHex"]
        .as_str()
        .or_else(|| fm["iv"].as_str())?
        .to_owned();
    if key_hex.is_empty() || iv_hex.is_empty() {
        return None;
    }
    let media_type = fm["mediaType"]
        .as_str()
        .filter(|kind| !kind.is_empty())
        .unwrap_or(kind_type);
    Some((
        MediaDescriptor {
            kind: media_kind(media_type),
            url,
            sha256,
            key_hex,
            iv_hex,
            mime_type: fm["mimeType"]
                .as_str()
                .unwrap_or("application/octet-stream")
                .to_owned(),
            duration_s: fm["duration"].as_f64(),
            size: fm["size"].as_f64(),
            servers: media_servers(&fm),
        },
        caption,
    ))
}

/// Parse one rumor's decrypted content into the envelope the daemon handles.
pub fn parse_envelope(content: &str) -> Envelope {
    let parsed: Option<Value> = serde_json::from_str(content).ok();
    let envelope = parsed
        .as_ref()
        .filter(|value| value.is_object())
        .filter(|value| value["type"].is_string());
    let Some(envelope) = envelope else {
        // Not a JSON object with a string `type`: standard NIP-17 plain text.
        return Envelope::Plain(content.to_owned());
    };
    let kind = envelope["type"].as_str().unwrap_or_default();
    if matches!(kind, "presence-ping" | "presence-pong") {
        return Envelope::Ignored;
    }
    if kind == "delete-notification" {
        let message_ids: Vec<String> = envelope["eventIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty() && id.encode_utf16().count() <= MAX_DELETE_ID_LEN)
            .take(MAX_DELETE_IDS)
            .map(str::to_owned)
            .collect();
        return if message_ids.is_empty() {
            Envelope::Ignored
        } else {
            Envelope::Delete { message_ids }
        };
    }
    if MEDIA_ENVELOPE_TYPES.contains(&kind) {
        return match parse_media(envelope) {
            Some((media, caption)) => Envelope::Media {
                media,
                caption,
                id: envelope_id(envelope),
            },
            // A media type without a usable descriptor is dropped, never a
            // plain-text turn.
            None => Envelope::Ignored,
        };
    }
    if kind != "text" {
        return Envelope::Ignored;
    }
    match envelope["content"].as_str() {
        Some(content) => Envelope::Text {
            content: content.to_owned(),
            id: envelope_id(envelope),
        },
        None => Envelope::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn plain_nip17_text_is_its_own_envelope() {
        assert_eq!(
            parse_envelope("hello there"),
            Envelope::Plain("hello there".into())
        );
        // JSON without a string `type` is text too, not an envelope.
        assert_eq!(
            parse_envelope(r#"{"content":"hi"}"#),
            Envelope::Plain(r#"{"content":"hi"}"#.into())
        );
    }

    #[test]
    fn a_text_envelope_carries_its_content_and_app_id() {
        let content = json!({"type": "text", "content": "hi", "id": "app-1"}).to_string();
        assert_eq!(
            parse_envelope(&content),
            Envelope::Text {
                content: "hi".into(),
                id: Some("app-1".into())
            }
        );
        // An empty or missing id falls back to the caller's rumor id.
        let no_id = json!({"type": "text", "content": "hi", "id": ""}).to_string();
        assert_eq!(
            parse_envelope(&no_id),
            Envelope::Text {
                content: "hi".into(),
                id: None
            }
        );
    }

    #[test]
    fn presence_and_unknown_types_are_dropped() {
        for kind in ["presence-ping", "presence-pong", "reaction", "typing"] {
            let content = json!({"type": kind}).to_string();
            assert_eq!(parse_envelope(&content), Envelope::Ignored, "{kind}");
        }
    }

    #[test]
    fn a_dm_voice_note_parses_from_its_json_content() {
        let fm = json!({
            "url": "https://blossom.example/abc",
            "sha256": "abc123",
            "key": "aa",
            "iv": "bb",
            "mediaType": "voice",
            "mimeType": "audio/ogg",
            "duration": 4.5,
            "size": 2048,
            "mirrors": ["https://m2.example///", "http://plain.example", "https://m3.example"]
        });
        let content =
            json!({"type": "voice", "content": fm.to_string(), "id": "voice-1"}).to_string();
        let Envelope::Media { media, caption, id } = parse_envelope(&content) else {
            panic!("expected media");
        };
        assert_eq!(media.kind, MediaKind::Voice);
        assert_eq!(media.key_hex, "aa");
        assert_eq!(media.iv_hex, "bb");
        assert_eq!(media.mime_type, "audio/ogg");
        assert_eq!(media.duration_s, Some(4.5));
        assert_eq!(media.size, Some(2048.0));
        assert_eq!(
            media.servers,
            vec!["https://m2.example", "https://m3.example"]
        );
        assert_eq!(caption, "");
        assert_eq!(id.as_deref(), Some("voice-1"));
    }

    #[test]
    fn a_group_media_envelope_takes_file_metadata_and_the_caption() {
        let content = json!({
            "type": "image",
            "content": "look at this",
            "fileMetadata": {
                "url": "https://blossom.example/img",
                "sha256": "def456",
                "keyHex": "cc",
                "ivHex": "dd",
                "mediaType": "image",
                "mimeType": "image/png"
            }
        })
        .to_string();
        let Envelope::Media { media, caption, id } = parse_envelope(&content) else {
            panic!("expected media");
        };
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(media.url, "https://blossom.example/img");
        assert_eq!(media.key_hex, "cc");
        assert_eq!(media.iv_hex, "dd");
        assert_eq!(caption, "look at this");
        assert_eq!(id, None);
    }

    #[test]
    fn media_kind_maps_gif_and_unknown_to_file() {
        for (raw, expected) in [
            ("gif", MediaKind::File),
            ("file", MediaKind::File),
            ("image", MediaKind::Image),
            ("video", MediaKind::Video),
        ] {
            let content = json!({
                "type": raw,
                "content": json!({"url": "https://b/u", "sha256": "s", "key": "k", "iv": "i"}).to_string()
            })
            .to_string();
            match parse_envelope(&content) {
                Envelope::Media { media, .. } => assert_eq!(media.kind, expected, "{raw}"),
                other => panic!("{raw}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_media_envelope_without_a_usable_descriptor_is_dropped_not_text() {
        for content in [
            json!({"type": "voice", "content": "not json"}).to_string(),
            json!({"type": "image", "content": json!({"url": "https://b/u"}).to_string()})
                .to_string(),
            json!({"type": "file", "fileMetadata": {"url": "https://b/u", "sha256": "s", "key": "k", "iv": ""}}).to_string(),
        ] {
            assert_eq!(parse_envelope(&content), Envelope::Ignored, "{content}");
        }
    }

    #[test]
    fn media_servers_are_capped_at_eight() {
        let mirrors: Vec<String> = (0..12).map(|i| format!("https://m{i}.example")).collect();
        let content = json!({
            "type": "file",
            "content": json!({
                "url": "https://b/u", "sha256": "s", "key": "k", "iv": "i", "servers": mirrors
            }).to_string()
        })
        .to_string();
        match parse_envelope(&content) {
            Envelope::Media { media, .. } => assert_eq!(media.servers.len(), 8),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_delete_notification_keeps_valid_ids_only() {
        let long = "x".repeat(MAX_DELETE_ID_LEN + 1);
        let content = json!({
            "type": "delete-notification",
            "eventIds": ["a", "", 7, long, "b"]
        })
        .to_string();
        assert_eq!(
            parse_envelope(&content),
            Envelope::Delete {
                message_ids: vec!["a".into(), "b".into()]
            }
        );
        let empty = json!({"type": "delete-notification", "eventIds": []}).to_string();
        assert_eq!(parse_envelope(&empty), Envelope::Ignored);
    }
}
