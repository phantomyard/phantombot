//! Telegram message parsing and normalization (R5) — the Rust half of
//! `src/channels/telegram/parse.ts` (#162 moved it out of the monolithic
//! `channels/telegram.ts`).
//!
//! Pure functions that turn Telegram's raw `getUpdates` payloads into
//! channel-neutral messages: the attachment / reply-quote extraction, the
//! MIME→extension map, the per-chat inbox path helper, the chat-type
//! narrowing, the reaction diff, and the envelope sanitization that keeps
//! attacker-controlled fields (a display name, a quote) from forging our
//! bracketed prompt markers (#161 item f).
//!
//! The raw payloads are read as `serde_json::Value` with the JS helpers in
//! [`crate::js`], so a malformed or hand-crafted update gets the same verdict
//! as the TypeScript engine: `typeof x === "number"`, `Boolean(x)`,
//! `??`-nullish (not falsy) defaults and ECMAScript `trim()` are all honoured.

use std::path::PathBuf;

use serde::ser::Serializer;
use serde::Serialize;
use serde_json::Value;

use crate::js;
use crate::paths;

/// Telegram bot-API hard cap on file downloads (`getFile` rejects larger
/// files), in bytes.
pub const TELEGRAM_BOT_DOWNLOAD_CAP_BYTES: u64 = 20 * 1024 * 1024;

/// Max chars of quoted text forwarded into the agent prompt.
pub const REPLY_TO_SNIPPET_MAX: usize = 280;

/// A number that serializes the way JavaScript's `JSON.stringify` prints a
/// `number`: an integer without a `.0`, anything else via `f64`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JsNumber(pub f64);

impl Serialize for JsNumber {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let f = self.0;
        if let Some(u) = whole_u128(f) {
            return s.serialize_u128(u);
        }
        if let Some(i) = whole_i128(f) {
            return s.serialize_i128(i);
        }
        s.serialize_f64(f)
    }
}

/// A whole, non-negative number below JS's `1e21` integer cut-off — JS prints
/// those as full digits (`1e19` -> `10000000000000000000`, `2e19` ->
/// `20000000000000000000`), where `serialize_u64` / `serialize_i64` would
/// saturate. `u128` covers the whole window; Telegram ids are far below it.
fn whole_u128(f: f64) -> Option<u128> {
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 1e21 {
        Some(f as u128)
    } else {
        None
    }
}

/// The negative mirror of `whole_u128`: JS prints `-2e19` as
/// `-20000000000000000000` instead of saturating at `i64::MIN`.
fn whole_i128(f: f64) -> Option<i128> {
    if f.is_finite() && f < 0.0 && f.fract() == 0.0 && f > -1e21 {
        Some(f as i128)
    } else {
        None
    }
}

fn number_to_string(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{f:.0}")
    } else {
        format!("{f}")
    }
}

/// `Number.prototype.toString()` for a JSON number value, via the shared
/// JS `String(x)` helper.
fn value_to_string(v: &Value) -> String {
    js::to_string(Some(v))
}

/// `typeof x === "number"`.
fn is_number(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(_)))
}

fn as_number(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

/// JS `Number(v)` coercion for the rank comparator: numbers pass through,
/// strings parse (trimmed, empty is 0), booleans are 0/1, null is 0 and
/// anything else is NaN.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(a) => {
            if a.is_empty() {
                0.0
            } else if a.len() == 1 {
                js_number(&a[0])
            } else {
                f64::NAN
            }
        }
        _ => f64::NAN,
    }
}

/// The ECMAScript `\s` class: Unicode White_Space **minus** U+0085 (which JS
/// does not treat as white space) **plus** U+FEFF (a JS zero-width no-break
/// space; JS trims it, Rust does not).
fn js_is_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `str.replace(/\s+/g, " ")` under JS white-space semantics.
fn collapse_js_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.chars() {
        if js_is_space(c) {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(c);
        }
    }
    out
}

/// Sanitize a conversation id for use as a single on-disk path segment.
/// Windows forbids `< > : " / \ | ? *` and control chars; every reserved
/// char becomes `_`.
pub fn sanitize_path_segment(id: &str) -> String {
    id.chars()
        .map(|c| {
            let reserved = matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (c as u32) <= 0x1f;
            if reserved {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Per-chat inbox where Telegram attachments are saved:
/// `join(xdgDataHome(), "phantombot", "inbox", sanitizePathSegment(id))`.
pub fn inbox_dir(conversation_id: &str) -> PathBuf {
    paths::xdg_data_home()
        .join("phantombot")
        .join("inbox")
        .join(sanitize_path_segment(conversation_id))
}

/// JS `Number.prototype.toFixed(1)` for the MB figure.
fn to_fixed_1(v: f64) -> String {
    // JS strips the sign, then picks the nearest tenth and breaks ties toward
    // the larger magnitude (`(22.25).toFixed(1) === "22.3"`), while Rust's
    // `{:.1}` is half-to-even. Ties are reachable from real payloads: a
    // `file_size` of 23330816 bytes is exactly 22.25 MiB.
    if !v.is_finite() {
        return format!("{v:.1}");
    }
    let sign = if v < 0.0 { "-" } else { "" };
    // `{:.60}` prints the exact decimal expansion of the binary double for
    // any magnitude a byte count can reach, so the rounding decision is made
    // on the true value (as JS does) rather than on a rounded product.
    let exact = format!("{:.60}", v.abs());
    let (int_part, frac) = exact.split_once('.').expect("fixed format has a dot");
    let frac = frac.as_bytes();
    let mut digits: Vec<u8> = int_part
        .bytes()
        .chain(std::iter::once(frac[0]))
        .map(|b| b - b'0')
        .collect();
    // Second fractional digit >= 5 rounds the tenth up — that includes the
    // exact tie, which JS breaks away from zero.
    if frac[1] >= b'5' {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, 1);
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let last = digits.pop().unwrap_or(0);
    let int_str: String = digits.iter().map(|d| (d + b'0') as char).collect();
    format!("{sign}{int_str}.{last}")
}

/// Build the user message handed to the harness for an attachment-bearing
/// message: the caption plus one bracketed line naming the absolute path (or
/// why the download did not happen).
pub fn format_attachment_user_text(
    caption: Option<&str>,
    attachment: &TelegramAttachment,
    saved_path: Option<&str>,
    oversize_bytes: Option<u64>,
    download_error: Option<&str>,
) -> String {
    let caption_part = js::trim(caption.unwrap_or(""));
    let line = if let Some(path) = saved_path.filter(|p| !p.is_empty()) {
        format!("[attached: {path}]")
    } else if let Some(bytes) = oversize_bytes {
        let mb = to_fixed_1(bytes as f64 / 1024.0 / 1024.0);
        let name = js::to_string(Some(&attachment.file_name));
        format!("[attached but too large to fetch: {name} ({mb} MB > 20 MB Telegram bot-API cap)]")
    } else {
        let err = download_error
            .filter(|e| !e.is_empty())
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        let name = js::to_string(Some(&attachment.file_name));
        format!("[attached but couldn't download: {name}{err}]")
    };
    if caption_part.is_empty() {
        line
    } else {
        format!("{caption_part}\n\n{line}")
    }
}

/// One non-voice attachment (photo, document, audio, video, ...).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramAttachment {
    pub file_id: String,
    /// `raw.file_name ?? synthesize(...)`: normally a string, but a malformed
    /// payload keeps whatever JSON value it carried, like the TypeScript struct.
    pub file_name: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<Value>,
    /// One of `document`, `photo`, `audio`, `video`, `video_note`,
    /// `animation`, `sticker`.
    pub kind: &'static str,
}

/// Quoted-message metadata when the user tapped "Reply" on an earlier
/// message.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramReplyTo {
    pub message_id: JsNumber,
    pub text: String,
    pub from_bot: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramVoice {
    pub file_id: String,
    pub mime_type: Value,
    pub duration_s: Value,
}

/// The channel-neutral envelope plus Telegram's own fields.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramMessage {
    pub update_id: JsNumber,
    pub conversation_id: String,
    pub sender_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_username: Option<Value>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<TelegramVoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<TelegramAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<TelegramReplyTo>,
    /// `private` | `group` | `supergroup` | `channel`, when recognized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_type: Option<&'static str>,
}

/// A reaction change on a message (`message_reaction` updates).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelReaction {
    pub conversation_id: String,
    pub sender_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_username: Option<String>,
    pub target_message_id: String,
    pub emoji: String,
    /// `added` | `removed`.
    pub action: &'static str,
}

/// The result of one `getUpdates` payload.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedUpdates {
    pub updates: Vec<TelegramMessage>,
    pub reactions: Vec<ChannelReaction>,
    pub next_offset: JsNumber,
}

/// Map a MIME type to a file extension; unknown → a short cleaned subtype or
/// `.bin`.
pub fn extension_from_mime(mime: Option<&str>) -> String {
    let mime = match mime {
        Some(m) if !m.is_empty() => m,
        _ => return ".bin".to_string(),
    };
    let lower = mime.to_lowercase();
    let m = js::trim(lower.split(';').next().unwrap_or(""));
    match m {
        "image/jpeg" | "image/jpg" => ".jpg".to_string(),
        "image/png" => ".png".to_string(),
        "image/gif" => ".gif".to_string(),
        "image/webp" => ".webp".to_string(),
        "image/heic" => ".heic".to_string(),
        "application/pdf" => ".pdf".to_string(),
        "text/plain" => ".txt".to_string(),
        "text/markdown" => ".md".to_string(),
        "text/csv" => ".csv".to_string(),
        "application/json" => ".json".to_string(),
        "application/zip" => ".zip".to_string(),
        "audio/ogg" => ".ogg".to_string(),
        "audio/mpeg" => ".mp3".to_string(),
        "audio/mp4" => ".m4a".to_string(),
        "video/mp4" => ".mp4".to_string(),
        "video/quicktime" => ".mov".to_string(),
        "video/webm" => ".webm".to_string(),
        _ => {
            let sub = m.split('/').nth(1).unwrap_or("");
            let cleaned: String = sub
                .chars()
                .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                .take(8)
                .collect();
            if cleaned.is_empty() {
                ".bin".to_string()
            } else {
                format!(".{cleaned}")
            }
        }
    }
}

fn synthesize_file_name(msg_id: Option<f64>, kind: &str, mime: Option<&str>) -> String {
    let id = number_to_string(msg_id.unwrap_or(0.0));
    format!("{id}-{kind}{}", extension_from_mime(mime))
}

/// Walk a raw message looking for an attachment: the simple file kinds in
/// priority order, then the largest photo.
pub fn extract_attachment(msg: &serde_json::Map<String, Value>) -> Option<TelegramAttachment> {
    let msg_id = as_number(msg.get("message_id"));

    for kind in [
        "document",
        "audio",
        "video",
        "video_note",
        "animation",
        "sticker",
    ] {
        let Some(raw) = msg.get(kind) else { continue };
        if !js::truthy(Some(raw)) {
            continue;
        }
        let Some(obj) = raw.as_object() else { continue };
        let Some(Value::String(file_id)) = obj.get("file_id") else {
            continue;
        };
        let mime_raw = obj.get("mime_type");
        let mime_str = match mime_raw {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        };
        let file_name = match obj.get("file_name") {
            None | Some(Value::Null) => Value::String(synthesize_file_name(msg_id, kind, mime_str)),
            Some(other) => other.clone(),
        };
        let file_size = match obj.get("file_size") {
            Some(Value::Number(_)) => obj.get("file_size").cloned(),
            _ => None,
        };
        return Some(TelegramAttachment {
            file_id: file_id.clone(),
            file_name,
            file_size,
            mime_type: mime_raw.cloned(),
            kind: static_kind(kind),
        });
    }

    if let Some(Value::Array(photo)) = msg.get("photo") {
        if !photo.is_empty() {
            let mut sized: Vec<(&serde_json::Map<String, Value>, f64)> = photo
                .iter()
                .filter_map(|p| {
                    let obj = p.as_object()?;
                    match obj.get("file_id") {
                        Some(Value::String(_)) => {}
                        _ => return None,
                    }
                    // `p.file_size ?? (width*height ?? 0)`: only null/undefined
                    // fall through — any other value is kept and coerced
                    // numerically by the `b.rank - a.rank` comparator.
                    let rank = match obj.get("file_size") {
                        Some(v) if !v.is_null() => js_number(v),
                        _ => match (as_number(obj.get("width")), as_number(obj.get("height"))) {
                            (Some(w), Some(h)) => w * h,
                            _ => 0.0,
                        },
                    };
                    Some((obj, rank))
                })
                .collect();
            // JS Array.prototype.sort is stable; `sort_by` is too, and a NaN
            // comparator result counts as 0 (equal) exactly as it does in JS.
            sized.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            if let Some((best, _)) = sized.first() {
                let file_id = match best.get("file_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => unreachable!(),
                };
                let file_size = match best.get("file_size") {
                    Some(Value::Number(_)) => best.get("file_size").cloned(),
                    _ => None,
                };
                return Some(TelegramAttachment {
                    file_id,
                    file_name: Value::String(synthesize_file_name(
                        msg_id,
                        "photo",
                        Some("image/jpeg"),
                    )),
                    file_size,
                    mime_type: Some(Value::String("image/jpeg".into())),
                    kind: "photo",
                });
            }
        }
    }

    None
}

fn static_kind(kind: &str) -> &'static str {
    match kind {
        "document" => "document",
        "audio" => "audio",
        "video" => "video",
        "video_note" => "video_note",
        "animation" => "animation",
        "sticker" => "sticker",
        _ => "document",
    }
}

/// Slice the first `max` UTF-16 code units, appending `…` when truncated.
/// A split surrogate pair becomes U+FFFD (JS `slice` keeps a lone surrogate).
fn truncate_utf16(s: &str, max: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= max {
        return s.to_string();
    }
    let head = String::from_utf16_lossy(&units[..max]);
    format!("{head}…")
}

/// Pull the subset of `reply_to_message` we forward into the agent envelope.
pub fn extract_reply_to(raw: Option<&Value>) -> Option<TelegramReplyTo> {
    let obj = raw?.as_object()?;
    // A missing raw field is `undefined` (falsy); an object is truthy.
    let message_id = match obj.get("message_id") {
        Some(Value::Number(n)) => n.as_f64()?,
        _ => return None,
    };
    let source = match obj.get("text") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => match obj.get("caption") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        },
    };
    let text = truncate_utf16(&source, REPLY_TO_SNIPPET_MAX);
    let from_bot = match obj.get("from") {
        Some(Value::Object(from)) => js::truthy(from.get("is_bot")),
        _ => false,
    };
    Some(TelegramReplyTo {
        message_id: JsNumber(message_id),
        text,
        from_bot,
    })
}

/// Neutralize untrusted text before it goes inside one of our bracketed
/// `[...]` envelope markers (#161, item f): collapse whitespace to single
/// spaces and swap ASCII brackets for fullwidth look-alikes.
pub fn sanitize_envelope_field(text: &str) -> String {
    let collapsed = collapse_js_ws(text);
    let swapped: String = collapsed
        .chars()
        .map(|c| match c {
            '[' => '［',
            ']' => '］',
            other => other,
        })
        .collect();
    js::trim(&swapped).to_string()
}

/// Render the `[in reply to …]` envelope line for a quoted message.
pub fn format_reply_to_context(reply_to: &TelegramReplyTo) -> String {
    let who = if reply_to.from_bot {
        format!(
            "your earlier message #{}",
            number_to_string(reply_to.message_id.0)
        )
    } else {
        format!(
            "user's earlier message #{}",
            number_to_string(reply_to.message_id.0)
        )
    };
    if reply_to.text.is_empty() {
        return format!("[in reply to {who} (no text content)]");
    }
    let snippet = sanitize_envelope_field(&reply_to.text);
    format!("[in reply to {who}: \"{snippet}\"]")
}

/// Narrow Telegram's free-string `chat.type` to the set we model.
pub fn normalize_chat_type(raw: Option<&Value>) -> Option<&'static str> {
    match raw {
        Some(Value::String(s)) => match s.as_str() {
            "private" => Some("private"),
            "group" => Some("group"),
            "supergroup" => Some("supergroup"),
            "channel" => Some("channel"),
            _ => None,
        },
        _ => None,
    }
}

/// `[A-Za-z0-9_]` — the JS `\w` class that `\b` is built from.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn char_eq_ignore_case(a: char, b: char) -> bool {
    if a == b {
        return true;
    }
    a.to_lowercase().eq(b.to_lowercase())
}

/// Strip every standalone, case-insensitive `@username` mention from a group
/// message, then collapse the whitespace the removal leaves behind.
pub fn strip_bot_mention(text: &str, username: Option<&str>) -> String {
    let Some(username) = username.filter(|u| !u.is_empty()) else {
        return text.to_string();
    };
    if text.is_empty() {
        return String::new();
    }
    let uname: Vec<char> = username.chars().collect();
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out: Vec<char> = Vec::with_capacity(n);
    let mut last = 0usize;
    let mut i = 0usize;
    while i < n {
        if chars[i] == '@' && i + 1 + uname.len() <= n {
            let mut matched = true;
            for (k, uc) in uname.iter().enumerate() {
                if !char_eq_ignore_case(chars[i + 1 + k], *uc) {
                    matched = false;
                    break;
                }
            }
            if matched {
                let end = i + 1 + uname.len();
                // `\b` after the username: the next char is not a word char.
                let boundary = end == n || !is_word_char(chars[end]);
                if boundary {
                    if i == 0 {
                        out.extend_from_slice(&chars[last..0]);
                        last = end;
                        i = end;
                        continue;
                    } else if js_is_space(chars[i - 1]) {
                        // The regex match includes the preceding whitespace
                        // char, which `"$1"` puts back.
                        out.extend_from_slice(&chars[last..i - 1]);
                        out.push(chars[i - 1]);
                        last = end;
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out.extend_from_slice(&chars[last..]);
    let stripped: String = out.into_iter().collect();
    // `replace(/[ \t]{2,}/g, " ")` then `trim()`: a single space or tab
    // stays as it was; only runs of two or more collapse to one space.
    let mut collapsed = String::with_capacity(stripped.len());
    let chars: Vec<char> = stripped.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' || c == '\t' {
            let start = i;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i - start >= 2 {
                collapsed.push(' ');
            } else {
                collapsed.push(c);
            }
        } else {
            collapsed.push(c);
            i += 1;
        }
    }
    js::trim(&collapsed).to_string()
}

fn emoji_set(entries: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(Value::Array(items)) = entries else {
        return out;
    };
    for e in items {
        let Some(obj) = e.as_object() else { continue };
        if !js::eq_str(obj.get("type"), "emoji") {
            continue;
        }
        if let Some(Value::String(emoji)) = obj.get("emoji") {
            if !emoji.is_empty() && !out.contains(emoji) {
                out.push(emoji.clone());
            }
        }
    }
    out
}

/// Turn one `message_reaction` update into zero or more reaction changes by
/// diffing the old and new sets.
pub fn parse_reaction(raw: Option<&Value>) -> Vec<ChannelReaction> {
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let chat_id = obj.get("chat").and_then(|c| c.get("id"));
    if !is_number(chat_id) {
        return Vec::new();
    }
    let message_id = obj.get("message_id");
    if !is_number(message_id) {
        return Vec::new();
    }
    let user = obj.get("user");
    let user_id = user.and_then(|u| u.get("id"));
    if !is_number(user_id) {
        return Vec::new();
    }
    let conversation_id = value_to_string(chat_id.unwrap());
    let sender_id = value_to_string(user_id.unwrap());
    // TS forwards any truthy `username` verbatim; the channel-neutral
    // ChannelReaction carries a String, so a malformed non-string username is
    // dropped rather than stringified (valid payloads are always strings).
    let from_username = match user.and_then(|u| u.get("username")) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let target_message_id = value_to_string(message_id.unwrap());

    let old_set = emoji_set(obj.get("old_reaction"));
    let new_set = emoji_set(obj.get("new_reaction"));
    let added: Vec<&String> = new_set.iter().filter(|e| !old_set.contains(e)).collect();
    let removed: Vec<&String> = old_set.iter().filter(|e| !new_set.contains(e)).collect();

    let mut reactions = Vec::new();
    for emoji in added {
        reactions.push(ChannelReaction {
            conversation_id: conversation_id.clone(),
            sender_id: sender_id.clone(),
            from_username: from_username.clone(),
            target_message_id: target_message_id.clone(),
            emoji: emoji.clone(),
            action: "added",
        });
    }
    for emoji in removed {
        reactions.push(ChannelReaction {
            conversation_id: conversation_id.clone(),
            sender_id: sender_id.clone(),
            from_username: from_username.clone(),
            target_message_id: target_message_id.clone(),
            emoji: emoji.clone(),
            action: "removed",
        });
    }
    reactions
}

/// Consume a Telegram `getUpdates` result array and return the messages we
/// care about (text or voice), any reaction changes, and the next offset.
pub fn parse_get_updates_result(raw: &[Value], fallback_offset: f64) -> ParsedUpdates {
    let mut updates: Vec<TelegramMessage> = Vec::new();
    let mut reactions: Vec<ChannelReaction> = Vec::new();
    let mut next_offset = fallback_offset;

    for u in raw {
        let Some(obj) = u.as_object() else { continue };
        if let Some(uid) = as_number(obj.get("update_id")) {
            next_offset = next_offset.max(uid + 1.0);
        }
        if js::truthy(obj.get("message_reaction")) {
            reactions.extend(parse_reaction(obj.get("message_reaction")));
            continue;
        }
        let update_id = match as_number(obj.get("update_id")) {
            Some(n) => n,
            None => continue,
        };
        let Some(msg) = obj.get("message").and_then(|m| m.as_object()) else {
            continue;
        };
        let chat_id = msg.get("chat").and_then(|c| c.get("id"));
        if !is_number(chat_id) {
            continue;
        }
        let from_id = msg.get("from").and_then(|f| f.get("id"));
        if !is_number(from_id) {
            continue;
        }
        let chat_id_v = chat_id.unwrap().clone();
        let from_id_v = from_id.unwrap().clone();
        let conversation_id = value_to_string(&chat_id_v);
        let sender_id = value_to_string(&from_id_v);
        let from_username = msg.get("from").and_then(|f| f.get("username")).cloned();

        let reply_to = extract_reply_to(msg.get("reply_to_message"));
        let chat_type = normalize_chat_type(msg.get("chat").and_then(|c| c.get("type")));

        if let Some(attachment) = extract_attachment(msg) {
            let caption_from_media = match msg.get("caption") {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            };
            let caption_from_text = match msg.get("text") {
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                _ => None,
            };
            updates.push(TelegramMessage {
                update_id: JsNumber(update_id),
                conversation_id,
                sender_id,
                from_username,
                text: String::new(),
                caption: caption_from_media.or(caption_from_text),
                voice: None,
                attachment: Some(attachment),
                reply_to,
                chat_type,
            });
            continue;
        }
        if let Some(Value::String(text)) = msg.get("text") {
            if !text.is_empty() {
                updates.push(TelegramMessage {
                    update_id: JsNumber(update_id),
                    conversation_id,
                    sender_id,
                    from_username,
                    text: text.clone(),
                    caption: None,
                    voice: None,
                    attachment: None,
                    reply_to,
                    chat_type,
                });
                continue;
            }
        }
        if let Some(voice) = msg.get("voice") {
            if js::truthy(Some(voice)) {
                let file_id = match voice.get("file_id") {
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => None,
                };
                if let Some(file_id) = file_id {
                    let mime_type = match voice.get("mime_type") {
                        None | Some(Value::Null) => Value::String("audio/ogg".into()),
                        Some(v) => v.clone(),
                    };
                    let duration_s = match voice.get("duration") {
                        None | Some(Value::Null) => Value::from(0),
                        Some(v) => v.clone(),
                    };
                    updates.push(TelegramMessage {
                        update_id: JsNumber(update_id),
                        conversation_id,
                        sender_id,
                        from_username,
                        text: String::new(),
                        caption: None,
                        voice: Some(TelegramVoice {
                            file_id,
                            mime_type,
                            duration_s,
                        }),
                        attachment: None,
                        reply_to,
                        chat_type,
                    });
                }
            }
        }
    }

    ParsedUpdates {
        updates,
        reactions,
        next_offset: JsNumber(next_offset),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg_obj(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn sanitize_path_segment_maps_windows_reserved_chars() {
        assert_eq!(sanitize_path_segment("-1001234567890"), "-1001234567890");
        assert_eq!(sanitize_path_segment("acp:abc123"), "acp_abc123");
        assert_eq!(
            sanitize_path_segment("a<b>c:d\"e/f\\g|h?i*j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(sanitize_path_segment("nul\u{0}\u{1f}end"), "nul__end");
        assert_eq!(sanitize_path_segment("hexnpub0123"), "hexnpub0123");
    }

    #[test]
    fn inbox_dir_is_under_xdg_data_home() {
        let p = inbox_dir("acp:deadbeef");
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(s.ends_with("/phantombot/inbox/acp_deadbeef"), "{s}");
    }

    #[test]
    fn extension_from_mime_known_and_fallback() {
        assert_eq!(extension_from_mime(None), ".bin");
        assert_eq!(extension_from_mime(Some("")), ".bin");
        assert_eq!(extension_from_mime(Some("image/jpeg")), ".jpg");
        assert_eq!(extension_from_mime(Some("IMAGE/JPG")), ".jpg");
        assert_eq!(
            extension_from_mime(Some("image/png; charset=binary")),
            ".png"
        );
        assert_eq!(extension_from_mime(Some("audio/ogg")), ".ogg");
        assert_eq!(extension_from_mime(Some("video/quicktime")), ".mov");
        assert_eq!(
            extension_from_mime(Some(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            )),
            ".vndopenx"
        );
        assert_eq!(extension_from_mime(Some("application/+++")), ".bin");
        assert_eq!(extension_from_mime(Some("weird")), ".bin");
    }

    #[test]
    fn extract_attachment_priority_and_file_name() {
        let m = msg_obj(json!({
            "message_id": 42,
            "document": {"file_id": "D1", "file_name": "report.pdf", "mime_type": "application/pdf", "file_size": 1234},
            "photo": [{"file_id": "P1", "file_size": 9}]
        }));
        let a = extract_attachment(&m).unwrap();
        assert_eq!(a.kind, "document");
        assert_eq!(a.file_id, "D1");
        assert_eq!(a.file_name, json!("report.pdf"));
        assert_eq!(a.file_size, Some(json!(1234)));
        assert_eq!(a.mime_type, Some(json!("application/pdf")));
    }

    #[test]
    fn extract_attachment_synthesizes_name_when_missing() {
        let m = msg_obj(json!({
            "message_id": 7,
            "audio": {"file_id": "A1", "mime_type": "audio/ogg"}
        }));
        let a = extract_attachment(&m).unwrap();
        assert_eq!(a.kind, "audio");
        assert_eq!(a.file_name, json!("7-audio.ogg"));
    }

    #[test]
    fn extract_attachment_keeps_empty_file_name_and_unknown_mime() {
        let m = msg_obj(json!({
            "message_id": 7,
            "document": {"file_id": "D", "file_name": "", "mime_type": "application/weird"}
        }));
        let a = extract_attachment(&m).unwrap();
        assert_eq!(a.file_name, json!(""));
        assert_eq!(a.mime_type, Some(json!("application/weird")));
    }

    #[test]
    fn extract_attachment_picks_largest_photo() {
        let m = msg_obj(json!({
            "message_id": 9,
            "photo": [
                {"file_id": "small", "width": 90, "height": 90},
                {"file_id": "big", "file_size": 5000},
                {"file_id": "mid", "width": 320, "height": 320}
            ]
        }));
        let a = extract_attachment(&m).unwrap();
        assert_eq!(a.kind, "photo");
        // 320*320 = 102400 outranks the 5000-byte entry.
        assert_eq!(a.file_id, "mid");
        assert_eq!(a.file_name, json!("9-photo.jpg"));
        assert_eq!(a.mime_type, Some(json!("image/jpeg")));
        assert_eq!(a.file_size, None);
    }

    #[test]
    fn extract_attachment_photo_tie_keeps_first_and_skips_non_string_ids() {
        let m = msg_obj(json!({
            "message_id": 9,
            "photo": [
                {"file_id": 5, "file_size": 9999},
                {"file_id": "first", "width": 10, "height": 10},
                {"file_id": "second", "width": 10, "height": 10}
            ]
        }));
        let a = extract_attachment(&m).unwrap();
        assert_eq!(a.file_id, "first");
        assert_eq!(a.file_size, None);
    }

    #[test]
    fn extract_attachment_ignores_voice_only_and_empty_photo() {
        let m = msg_obj(json!({
            "message_id": 1,
            "voice": {"file_id": "V", "duration": 3},
            "photo": []
        }));
        assert!(extract_attachment(&m).is_none());
    }

    #[test]
    fn format_attachment_user_text_variants() {
        let att = TelegramAttachment {
            file_id: "F".into(),
            file_name: json!("photo.jpg"),
            file_size: None,
            mime_type: None,
            kind: "photo",
        };
        assert_eq!(
            format_attachment_user_text(
                Some("  look  "),
                &att,
                Some("/tmp/x/photo.jpg"),
                None,
                None
            ),
            "look\n\n[attached: /tmp/x/photo.jpg]"
        );
        assert_eq!(
            format_attachment_user_text(None, &att, Some("/tmp/x/photo.jpg"), None, None),
            "[attached: /tmp/x/photo.jpg]"
        );
        assert_eq!(
            format_attachment_user_text(Some(""), &att, None, Some(25 * 1024 * 1024), None),
            "[attached but too large to fetch: photo.jpg (25.0 MB > 20 MB Telegram bot-API cap)]"
        );
        // 23330816 bytes is exactly 22.25 MiB — a tie JS prints as "22.3".
        assert_eq!(
            format_attachment_user_text(None, &att, None, Some(23330816), None),
            "[attached but too large to fetch: photo.jpg (22.3 MB > 20 MB Telegram bot-API cap)]"
        );
        assert_eq!(
            format_attachment_user_text(None, &att, None, None, Some("getFile 400")),
            "[attached but couldn't download: photo.jpg (getFile 400)]"
        );
        assert_eq!(
            format_attachment_user_text(None, &att, None, None, None),
            "[attached but couldn't download: photo.jpg]"
        );
        // An empty savedPath is falsy in JS, so the next branch wins.
        assert_eq!(
            format_attachment_user_text(None, &att, Some(""), None, None),
            "[attached but couldn't download: photo.jpg]"
        );
    }

    #[test]
    fn to_fixed_1_matches_js_to_fixed_one_decimal() {
        // JS strips the sign and breaks ties away from zero; `{:.1}` is
        // half-to-even and would print "1.2" / "22.2" here.
        assert_eq!(to_fixed_1(0.0), "0.0");
        assert_eq!(to_fixed_1(1.25), "1.3");
        assert_eq!(to_fixed_1(20.0), "20.0");
        assert_eq!(to_fixed_1(19.96), "20.0");
        assert_eq!(to_fixed_1(19.95), "19.9");
        // 23330816 bytes is exactly 22.25 MiB — a tie reachable from a real
        // Telegram `file_size`.
        assert_eq!(to_fixed_1(23330816.0 / 1024.0 / 1024.0), "22.3");
        assert_eq!(to_fixed_1(-1.25), "-1.3");
        assert_eq!(to_fixed_1(20.0), "20.0");
        assert_eq!(to_fixed_1(19.96), "20.0");
        assert_eq!(to_fixed_1(19.95), "19.9");
    }

    #[test]
    fn js_number_prints_whole_numbers_past_i64_max_as_full_digits() {
        // JS prints 1e19 as 10000000000000000000; i64 saturates here.
        assert_eq!(number_to_string(1e19), "10000000000000000000");
        assert_eq!(js_to_json(&JsNumber(1e19)), "10000000000000000000");
        // Above u64::MAX but still under JS's 1e21 cut-off, both signs.
        assert_eq!(number_to_string(2e19), "20000000000000000000");
        assert_eq!(js_to_json(&JsNumber(2e19)), "20000000000000000000");
        assert_eq!(js_to_json(&JsNumber(-2e19)), "-20000000000000000000");
        assert_eq!(js_to_json(&JsNumber(5.0)), "5");
        assert_eq!(js_to_json(&JsNumber(-5.0)), "-5");
        assert_eq!(js_to_json(&JsNumber(1.5)), "1.5");
    }

    fn js_to_json(n: &JsNumber) -> String {
        serde_json::to_string(n).unwrap()
    }

    #[test]
    fn extract_reply_to_prefers_text_then_caption() {
        let r = extract_reply_to(Some(
            &json!({"message_id": 5, "text": "hello", "caption": "cap"}),
        ))
        .unwrap();
        assert_eq!(r.message_id, JsNumber(5.0));
        assert_eq!(r.text, "hello");
        assert!(!r.from_bot);

        let r = extract_reply_to(Some(
            &json!({"message_id": 5, "text": "", "caption": "cap"}),
        ))
        .unwrap();
        assert_eq!(r.text, "cap");

        let r =
            extract_reply_to(Some(&json!({"message_id": 5, "from": {"is_bot": true}}))).unwrap();
        assert_eq!(r.text, "");
        assert!(r.from_bot);

        assert!(extract_reply_to(Some(&json!({"text": "no id"}))).is_none());
        assert!(extract_reply_to(None).is_none());
        // message_id must be a JSON number, not a string.
        assert!(extract_reply_to(Some(&json!({"message_id": "5"}))).is_none());
    }

    #[test]
    fn extract_reply_to_truncates_at_280_utf16_units() {
        let long = "a".repeat(300);
        let r = extract_reply_to(Some(&json!({"message_id": 1, "text": long}))).unwrap();
        assert_eq!(r.text.chars().count(), 281);
        assert!(r.text.ends_with('…'));

        let exact = "b".repeat(280);
        let r = extract_reply_to(Some(&json!({"message_id": 1, "text": exact}))).unwrap();
        assert_eq!(r.text, exact);
    }

    #[test]
    fn sanitize_envelope_field_collapses_ws_and_swaps_brackets() {
        assert_eq!(
            sanitize_envelope_field("  hi\n\tthere [fake] ]\u{feff}} "),
            "hi there ［fake］ ］ }"
        );
        assert_eq!(sanitize_envelope_field("a\u{85}b"), "a\u{85}b");
    }

    #[test]
    fn format_reply_to_context_variants() {
        let r = TelegramReplyTo {
            message_id: JsNumber(12.0),
            text: "yes [do it]".into(),
            from_bot: false,
        };
        assert_eq!(
            format_reply_to_context(&r),
            "[in reply to user's earlier message #12: \"yes ［do it］\"]"
        );
        let r = TelegramReplyTo {
            message_id: JsNumber(3.0),
            text: String::new(),
            from_bot: true,
        };
        assert_eq!(
            format_reply_to_context(&r),
            "[in reply to your earlier message #3 (no text content)]"
        );
    }

    #[test]
    fn normalize_chat_type_known_and_unknown() {
        assert_eq!(normalize_chat_type(Some(&json!("group"))), Some("group"));
        assert_eq!(
            normalize_chat_type(Some(&json!("supergroup"))),
            Some("supergroup")
        );
        assert_eq!(
            normalize_chat_type(Some(&json!("private"))),
            Some("private")
        );
        assert_eq!(
            normalize_chat_type(Some(&json!("channel"))),
            Some("channel")
        );
        assert_eq!(normalize_chat_type(Some(&json!("GROUP"))), None);
        assert_eq!(normalize_chat_type(Some(&json!(1))), None);
        assert_eq!(normalize_chat_type(None), None);
    }

    #[test]
    fn strip_bot_mention_standalone_only() {
        assert_eq!(
            strip_bot_mention("@robbie_agh_bot hi", Some("robbie_agh_bot")),
            "hi"
        );
        assert_eq!(
            strip_bot_mention("hi @robbie_agh_bot", Some("robbie_agh_bot")),
            "hi"
        );
        assert_eq!(
            strip_bot_mention("hi @ROBBIE_AGH_BOT there", Some("robbie_agh_bot")),
            "hi there"
        );
        assert_eq!(
            strip_bot_mention("@robbie_agh_bot @robbie_agh_bot hi", Some("robbie_agh_bot")),
            "hi"
        );
        // Glued to a word (email-like) is not a mention.
        assert_eq!(
            strip_bot_mention("x@robbie_agh_bot", Some("robbie_agh_bot")),
            "x@robbie_agh_bot"
        );
        assert_eq!(
            strip_bot_mention("@robbie_agh_botx hi", Some("robbie_agh_bot")),
            "@robbie_agh_botx hi"
        );
        // Punctuation after the mention is a boundary.
        assert_eq!(
            strip_bot_mention("@robbie_agh_bot, hello", Some("robbie_agh_bot")),
            ", hello"
        );
        // No username → untouched.
        assert_eq!(strip_bot_mention("@x hi", None), "@x hi");
        assert_eq!(strip_bot_mention("", Some("x")), "");
        // Newlines are preserved, only runs of spaces/tabs collapse.
        assert_eq!(
            strip_bot_mention("a\n\n@robbie_agh_bot  b", Some("robbie_agh_bot")),
            "a\n\n b"
        );
    }

    #[test]
    fn parse_reaction_diffs_old_and_new() {
        let raw = json!({
            "chat": {"id": -100123, "type": "supergroup"},
            "message_id": 77,
            "user": {"id": 5, "username": "ann"},
            "old_reaction": [{"type": "emoji", "emoji": "👍"}, {"type": "custom_emoji", "custom_emoji_id": "x"}],
            "new_reaction": [{"type": "emoji", "emoji": "👍"}, {"type": "emoji", "emoji": "🎉"}, {"type": "emoji", "emoji": "🎉"}]
        });
        let r = parse_reaction(Some(&raw));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].emoji, "🎉");
        assert_eq!(r[0].action, "added");
        assert_eq!(r[0].conversation_id, "-100123");
        assert_eq!(r[0].sender_id, "5");
        assert_eq!(r[0].from_username.as_deref(), Some("ann"));
        assert_eq!(r[0].target_message_id, "77");
    }

    #[test]
    fn parse_reaction_removed_and_filters() {
        let raw = json!({
            "chat": {"id": 10},
            "message_id": 3,
            "user": {"id": 9},
            "old_reaction": [{"type": "emoji", "emoji": "❤️"}],
            "new_reaction": []
        });
        let r = parse_reaction(Some(&raw));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].action, "removed");
        assert_eq!(r[0].emoji, "❤️");
        assert!(r[0].from_username.is_none());

        // Missing chat/message/user ids drop the update entirely.
        assert!(parse_reaction(Some(&json!({"message_id": 3, "user": {"id": 9}}))).is_empty());
        assert!(parse_reaction(Some(&json!({"chat": {"id": 1}, "user": {"id": 9}}))).is_empty());
        assert!(parse_reaction(Some(&json!({"chat": {"id": 1}, "message_id": 3}))).is_empty());
        assert!(parse_reaction(None).is_empty());
        // String ids are not numbers.
        assert!(parse_reaction(Some(
            &json!({"chat": {"id": "1"}, "message_id": 3, "user": {"id": 9}})
        ))
        .is_empty());
    }

    #[test]
    fn parse_get_updates_text_voice_and_attachment() {
        let raw = vec![
            json!({"update_id": 100, "message": {
                "message_id": 1, "chat": {"id": 500, "type": "private"},
                "from": {"id": 7, "username": "ann"}, "text": "hello",
                "reply_to_message": {"message_id": 1, "text": "quoted"}
            }}),
            json!({"update_id": 99, "message": {
                "message_id": 2, "chat": {"id": -500, "type": "group"},
                "from": {"id": 8}, "voice": {"file_id": "V", "duration": 4}
            }}),
            json!({"update_id": 101, "message": {
                "message_id": 3, "chat": {"id": 500, "type": "group"},
                "from": {"id": 7}, "caption": "cap",
                "document": {"file_id": "D", "file_name": "a.pdf", "mime_type": "application/pdf"}
            }}),
        ];
        let parsed = parse_get_updates_result(&raw, 5.0);
        assert_eq!(parsed.next_offset, JsNumber(102.0));
        assert_eq!(parsed.updates.len(), 3);

        let first = &parsed.updates[0];
        assert_eq!(first.update_id, JsNumber(100.0));
        assert_eq!(first.conversation_id, "500");
        assert_eq!(first.sender_id, "7");
        assert_eq!(first.from_username, Some(json!("ann")));
        assert_eq!(first.text, "hello");
        assert_eq!(first.chat_type, Some("private"));
        assert_eq!(first.reply_to.as_ref().unwrap().text, "quoted");

        let voice = &parsed.updates[1];
        assert_eq!(voice.conversation_id, "-500");
        assert_eq!(voice.text, "");
        let v = voice.voice.as_ref().unwrap();
        assert_eq!(v.file_id, "V");
        assert_eq!(v.mime_type, json!("audio/ogg"));
        assert_eq!(v.duration_s, json!(4));
        assert!(voice.caption.is_none());

        let att = &parsed.updates[2];
        assert_eq!(att.caption.as_deref(), Some("cap"));
        assert_eq!(att.text, "");
        assert_eq!(att.attachment.as_ref().unwrap().file_name, json!("a.pdf"));
    }

    #[test]
    fn parse_get_updates_drops_incomplete_updates_and_handles_reactions() {
        let raw = vec![
            json!({"update_id": 50, "message_reaction": {
                "chat": {"id": 500}, "message_id": 1, "user": {"id": 7},
                "old_reaction": [], "new_reaction": [{"type": "emoji", "emoji": "👍"}]
            }}),
            json!({"update_id": 51, "message": {"chat": {"id": 500}, "from": {"id": 1}, "text": "no message_id"}}),
            json!({"update_id": 52, "message": {"message_id": 1, "chat": {"id": 500}, "from": {"id": 1}, "text": ""}}),
            json!({"update_id": 53, "message": {"message_id": 1, "from": {"id": 1}, "text": "no chat"}}),
            json!({"update_id": 54, "message": {"message_id": 1, "chat": {"id": 500}, "from": {"id": 1}, "text": "ok"}}),
            json!({"message": {"message_id": 1, "chat": {"id": 1}, "from": {"id": 1}, "text": "no update_id"}}),
        ];
        let parsed = parse_get_updates_result(&raw, 0.0);
        assert_eq!(parsed.next_offset, JsNumber(55.0));
        // message_id is not required for a text message; empty text is.
        assert_eq!(parsed.updates.len(), 2);
        assert_eq!(parsed.updates[0].text, "no message_id");
        assert_eq!(parsed.updates[1].text, "ok");
        assert_eq!(parsed.reactions.len(), 1);
        assert_eq!(parsed.reactions[0].emoji, "👍");
        assert!(parsed.updates[0].caption.is_none());
    }

    #[test]
    fn parse_get_updates_caption_nullish_not_falsy() {
        // An empty caption string is kept (?? only skips null/undefined).
        let raw = vec![json!({"update_id": 1, "message": {
            "message_id": 1, "chat": {"id": 1}, "from": {"id": 2},
            "caption": "", "text": "text-as-caption",
            "photo": [{"file_id": "P"}]
        }})];
        let parsed = parse_get_updates_result(&raw, 0.0);
        let m = &parsed.updates[0];
        assert_eq!(m.caption.as_deref(), Some(""));
        assert_eq!(m.text, "");
    }

    #[test]
    fn parse_get_updates_voice_empty_mime_kept() {
        let raw = vec![json!({"update_id": 1, "message": {
            "message_id": 1, "chat": {"id": 1}, "from": {"id": 2},
            "voice": {"file_id": "", "mime_type": ""}
        }})];
        let parsed = parse_get_updates_result(&raw, 0.0);
        let v = parsed.updates[0].voice.as_ref().unwrap();
        assert_eq!(v.file_id, "");
        assert_eq!(v.mime_type, json!(""));
        assert_eq!(v.duration_s, json!(0));
    }

    #[test]
    fn serialized_shape_matches_ts_field_names() {
        let raw = vec![json!({"update_id": 1, "message": {
            "message_id": 1, "chat": {"id": 1, "type": "private"},
            "from": {"id": 2}, "text": "hi"
        }})];
        let parsed = parse_get_updates_result(&raw, 0.0);
        let v = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            v,
            json!({
                "updates": [{
                    "updateId": 1,
                    "conversationId": "1",
                    "senderId": "2",
                    "text": "hi",
                    "chatType": "private"
                }],
                "reactions": [],
                "nextOffset": 2
            })
        );
    }
}
