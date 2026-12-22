//! P2P wire-frame contract with the PhantomChat PWA (src/p2p/frame.ts).
//!
//! The PWA and phantombot speak the SAME wire language as a Nostr relay: the
//! PWA forwards the exact kind-1059 gift-wrap it published, framed as a
//! standard relay `["EVENT", wrap]` message. The node is a dumb, encrypted-wrap
//! relay: it validates the frame, reads the recipient's real pubkey off the
//! wrap's `p` tag, and forwards the sealed wrap. Signatures are NOT verified
//! here — the receiving PWA re-verifies on ingest.
//!
//! The frame round-trips through `JSON.stringify` on the TypeScript side, so
//! objects keep JavaScript member order — `serde_json`'s map sorts keys and
//! would reorder a wrap on the wire. A tiny ordered JSON tree over serde_json's
//! parser keeps insertion order (and JSON.parse's duplicate-key rule: first
//! position, last value).
//!
//! Parity notes (unreachable in real frames, documented as in the other R5
//! JSON ports):
//! - A number outside f64 range (`1e400`) is a serde parse error here; JavaScript
//!   JSON.parse yields Infinity, which JSON.stringify would then print as null.
//! - `JSON.stringify` refuses a BigInt that JSON.parse never produces; nothing
//!   to reproduce.

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// The relay-wire kind carried over the bridge: a NIP-59 gift-wrap.
pub const GIFTWRAP_KIND: i32 = 1059;

/// The NIP-01 OK message a receiver sends for a wrap it took in (#542).
pub const P2P_OK_MESSAGE: &str = "p2p";

/// Longest event id accepted in an OK frame (hex ids are 64 chars).
const MAX_OK_EVENT_ID_LEN: usize = 128;

/// A parsed JSON value in JavaScript member order, rendered the way
/// `JSON.stringify` renders it (compact, insertion order).
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// `JSON.stringify(n)` for a finite double: shortest round-trip digits,
/// decimal between 1e-6 and 1e21, exponent (`1e-7`, `1.5e+21`) outside, `-0`
/// as `0`; a non-finite double prints as `null`.
fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return "null".into();
    }
    let a = n.abs();
    if (1e-6..1e21).contains(&a) {
        return format!("{n}");
    }
    let e = format!("{n:e}");
    match e.split_once('e') {
        Some((m, exp)) if !exp.starts_with('-') => format!("{m}e+{exp}"),
        _ => e,
    }
}

fn js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Json::Null => f.write_str("null"),
            Json::Bool(b) => write!(f, "{b}"),
            Json::Num(n) => f.write_str(&js_number(*n)),
            Json::Str(s) => f.write_str(&js_string(s)),
            Json::Arr(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{item}")?;
                }
                f.write_str("]")
            }
            Json::Obj(entries) => {
                f.write_str("{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        f.write_str(",")?;
                    }
                    f.write_str(&js_string(k))?;
                    f.write_str(":")?;
                    write!(f, "{v}")?;
                }
                f.write_str("}")
            }
        }
    }
}

/// `JSON.parse` into the ordered tree; `None` for text that is not JSON (the
/// callers treat a bad frame as a dropped frame, never a throw).
pub fn parse_json(text: &str) -> Option<Json> {
    serde_json::from_str::<Ordered>(text).ok().map(|o| o.0)
}

/// Deserialize hook that keeps object member order (serde_json's map sorts).
struct Ordered(Json);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> Result<Ordered, E> {
                Ok(Ordered(Json::Null))
            }
            fn visit_none<E>(self) -> Result<Ordered, E> {
                Ok(Ordered(Json::Null))
            }
            fn visit_bool<E>(self, b: bool) -> Result<Ordered, E> {
                Ok(Ordered(Json::Bool(b)))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n as f64)))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n as f64)))
            }
            fn visit_f64<E>(self, n: f64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n)))
            }
            fn visit_str<E>(self, s: &str) -> Result<Ordered, E> {
                Ok(Ordered(Json::Str(s.to_string())))
            }
            fn visit_string<E>(self, s: String) -> Result<Ordered, E> {
                Ok(Ordered(Json::Str(s)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Ordered, A::Error> {
                let mut items = Vec::new();
                while let Some(Ordered(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Ordered(Json::Arr(items)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut entries: Vec<(String, Json)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Ordered(val) = map.next_value()?;
                    // JSON.parse: a repeated key keeps its first position and
                    // takes the last value.
                    match entries.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, old)) => *old = val,
                        None => entries.push((key, val)),
                    }
                }
                Ok(Ordered(Json::Obj(entries)))
            }
        }
        d.deserialize_any(V)
    }
}

/// A parsed, validated `["EVENT", wrap]` frame.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedEventFrame {
    /// The opaque gift-wrap event. The node forwards this verbatim.
    pub wrap: Json,
    /// The recipient's real pubkey (hex), read from the wrap's `p` tag.
    pub recipient_hex: String,
}

/// Shape a gift-wrap into the relay wire frame the PWA ingest expects:
/// `["EVENT", wrap]` as a JSON string. Symmetric with [`parse_event_frame`].
pub fn build_event_frame(wrap: &Json) -> String {
    format!("[\"EVENT\",{wrap}]")
}

/// Read the recipient's real pubkey off a gift-wrap: the first `p` tag value,
/// or `None` when the wrap carries none.
pub fn recipient_of_wrap(wrap: &Json) -> Option<String> {
    let tags = match wrap.get("tags") {
        Some(Json::Arr(tags)) => tags,
        _ => return None,
    };
    for tag in tags {
        if let Json::Arr(parts) = tag {
            if parts.first().and_then(Json::as_str) == Some("p") {
                if let Some(value) = parts.get(1).and_then(Json::as_str) {
                    if !value.is_empty() {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Minimal structural check that a value is a signed Nostr event we can relay
/// (the signature itself is not verified here).
pub fn looks_like_event(value: &Json) -> bool {
    let Json::Obj(_) = value else {
        return false;
    };
    matches!(value.get("id"), Some(Json::Str(_)))
        && matches!(value.get("pubkey"), Some(Json::Str(_)))
        && matches!(value.get("sig"), Some(Json::Str(_)))
        && matches!(value.get("content"), Some(Json::Str(_)))
        && matches!(value.get("kind"), Some(Json::Num(_)))
        && matches!(value.get("created_at"), Some(Json::Num(_)))
        && matches!(value.get("tags"), Some(Json::Arr(_)))
}

/// Parse a raw ws payload into a validated event frame, or `None` when it is
/// anything other than a well-formed `["EVENT", <gift-wrap>]`. Never throws:
/// a bad frame is dropped, not fatal. Only kind-1059 gift-wraps that carry a
/// recipient `p` tag pass.
pub fn parse_event_frame(raw: &str) -> Option<ParsedEventFrame> {
    let parsed = parse_json(raw)?;
    let Json::Arr(items) = parsed else {
        return None;
    };
    if items.first().and_then(Json::as_str) != Some("EVENT") {
        return None;
    }
    let wrap = items.get(1)?;
    if !looks_like_event(wrap) {
        return None;
    }
    if wrap.get("kind") != Some(&Json::Num(GIFTWRAP_KIND as f64)) {
        return None;
    }
    let recipient_hex = recipient_of_wrap(wrap)?;
    Some(ParsedEventFrame {
        wrap: wrap.clone(),
        recipient_hex,
    })
}

/// A parsed P2P delivery receipt (`["OK", id, accepted, msg?]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedOkFrame {
    pub event_id: String,
    pub accepted: bool,
}

/// Build the `["OK", id, true, "p2p"]` receipt for a wrap the receiver just
/// took in.
pub fn build_ok_frame(event_id: &str) -> String {
    format!(
        "[\"OK\",{},true,{}]",
        js_string(event_id),
        js_string(P2P_OK_MESSAGE)
    )
}

/// Parse a raw data-channel payload as an `["OK", id, accepted, msg?]` receipt,
/// or `None` for anything else. Never throws.
pub fn parse_ok_frame(raw: &str) -> Option<ParsedOkFrame> {
    // Cheap pre-check so every EVENT frame is not JSON-parsed twice.
    if !raw.starts_with("[\"OK\"") {
        return None;
    }
    let parsed = parse_json(raw)?;
    let Json::Arr(items) = parsed else {
        return None;
    };
    if items.first().and_then(Json::as_str) != Some("OK") {
        return None;
    }
    let event_id = items.get(1).and_then(Json::as_str)?;
    let accepted = match items.get(2) {
        Some(Json::Bool(b)) => *b,
        _ => return None,
    };
    if event_id.is_empty() || event_id.encode_utf16().count() > MAX_OK_EVENT_ID_LEN {
        return None;
    }
    Some(ParsedOkFrame {
        event_id: event_id.to_string(),
        accepted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(overrides: &[(&str, Json)]) -> Json {
        let mut entries = vec![
            ("id".to_string(), Json::Str("a".repeat(64))),
            ("pubkey".to_string(), Json::Str("b".repeat(64))),
            ("sig".to_string(), Json::Str("c".repeat(128))),
            ("kind".to_string(), Json::Num(GIFTWRAP_KIND as f64)),
            ("created_at".to_string(), Json::Num(1_700_000_000.0)),
            (
                "tags".to_string(),
                Json::Arr(vec![Json::Arr(vec![
                    Json::Str("p".into()),
                    Json::Str("d".repeat(64)),
                ])]),
            ),
            ("content".to_string(), Json::Str("sealed".into())),
        ];
        for (k, v) in overrides {
            match entries.iter_mut().find(|(key, _)| key == k) {
                Some((_, old)) => *old = v.clone(),
                None => entries.push((k.to_string(), v.clone())),
            }
        }
        Json::Obj(entries)
    }

    fn string(value: &str) -> Json {
        Json::Str(value.to_string())
    }

    #[test]
    fn build_then_parse_round_trips_a_gift_wrap() {
        let w = wrap(&[]);
        let frame = build_event_frame(&w);
        let parsed = parse_event_frame(&frame).expect("frame parses");
        assert_eq!(parsed.recipient_hex, "d".repeat(64));
        assert_eq!(
            parsed.wrap.get("id").and_then(Json::as_str),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(parsed.wrap, w);
    }

    #[test]
    fn build_event_frame_keeps_javascript_member_order() {
        let w = wrap(&[]);
        let frame = build_event_frame(&w);
        assert!(frame.starts_with("[\"EVENT\",{\"id\":\""));
        assert!(frame.contains(",\"pubkey\":\"bb"));
        assert!(frame.contains("\"kind\":1059"));
        assert!(frame.ends_with(",\"content\":\"sealed\"}]"));
    }

    #[test]
    fn recipient_of_wrap_reads_the_first_p_tag() {
        assert_eq!(recipient_of_wrap(&wrap(&[])), Some("d".repeat(64)));
        let tags = wrap(&[(
            "tags",
            Json::Arr(vec![
                Json::Arr(vec![string("e"), string("x")]),
                Json::Arr(vec![string("p"), string("e".repeat(64).as_str())]),
            ]),
        )]);
        assert_eq!(recipient_of_wrap(&tags), Some("e".repeat(64)));
        let no_p = wrap(&[(
            "tags",
            Json::Arr(vec![Json::Arr(vec![string("e"), string("x")])]),
        )]);
        assert_eq!(recipient_of_wrap(&no_p), None);
    }

    #[test]
    fn recipient_of_wrap_ignores_empty_or_non_string_p_values() {
        let empty = wrap(&[(
            "tags",
            Json::Arr(vec![
                Json::Arr(vec![string("p"), string("")]),
                Json::Arr(vec![string("p"), Json::Num(5.0)]),
                Json::Arr(vec![string("p"), string("ok")]),
            ]),
        )]);
        assert_eq!(recipient_of_wrap(&empty), Some("ok".into()));
        let not_array = wrap(&[("tags", string("nope"))]);
        assert_eq!(recipient_of_wrap(&not_array), None);
        assert_eq!(recipient_of_wrap(&Json::Null), None);
    }

    #[test]
    fn looks_like_event_guards_structure() {
        assert!(looks_like_event(&wrap(&[])));
        assert!(!looks_like_event(&Json::Obj(vec![])));
        assert!(!looks_like_event(&Json::Null));
        assert!(!looks_like_event(&wrap(&[("id", Json::Num(123.0))])));
        assert!(!looks_like_event(&wrap(&[("tags", string("x"))])));
        assert!(!looks_like_event(&Json::Arr(vec![])));
    }

    #[test]
    fn parse_event_frame_rejects_non_event_frames_and_junk() {
        assert!(parse_event_frame("not json").is_none());
        assert!(parse_event_frame("[\"REQ\",\"sub\",{}]").is_none());
        assert!(parse_event_frame("[\"CLOSE\",\"sub\"]").is_none());
        assert!(parse_event_frame("[\"EVENT\"]").is_none());
        assert!(parse_event_frame("[\"EVENT\",{\"bad\":true}]").is_none());
        assert!(parse_event_frame("{\"kind\":1059}").is_none());
    }

    #[test]
    fn parse_event_frame_rejects_a_non_giftwrap_kind() {
        let frame = build_event_frame(&wrap(&[("kind", Json::Num(1.0))]));
        assert!(parse_event_frame(&frame).is_none());
    }

    #[test]
    fn parse_event_frame_rejects_a_wrap_with_no_recipient_p_tag() {
        let frame = build_event_frame(&wrap(&[(
            "tags",
            Json::Arr(vec![Json::Arr(vec![string("e"), string("x")])]),
        )]));
        assert!(parse_event_frame(&frame).is_none());
    }

    #[test]
    fn parse_event_frame_keeps_the_wrap_member_order_and_duplicate_keys() {
        let raw = r#"["EVENT",{"sig":"s","id":"i","pubkey":"p","sig":"S","content":"c","kind":1059,"created_at":7,"tags":[["p","abc"]],"extra":null}]"#;
        let parsed = parse_event_frame(raw).expect("parses");
        assert_eq!(parsed.recipient_hex, "abc");
        // First position of a repeated key, last value; JSON.parse's rule.
        let expected = r#"["EVENT",{"sig":"S","id":"i","pubkey":"p","content":"c","kind":1059,"created_at":7,"tags":[["p","abc"]],"extra":null}]"#;
        assert_eq!(build_event_frame(&parsed.wrap), expected);
    }

    #[test]
    fn ok_receipt_round_trips_as_the_nip01_relay_ok_shape() {
        let frame = build_ok_frame("abc");
        assert_eq!(frame, "[\"OK\",\"abc\",true,\"p2p\"]");
        assert_eq!(
            parse_ok_frame(&frame),
            Some(ParsedOkFrame {
                event_id: "abc".into(),
                accepted: true
            })
        );
        assert_eq!(
            parse_ok_frame("[\"OK\",\"abc\",false,\"blocked: reason\"]"),
            Some(ParsedOkFrame {
                event_id: "abc".into(),
                accepted: false
            })
        );
    }

    #[test]
    fn parse_ok_frame_rejects_anything_that_is_not_a_well_formed_ok() {
        assert!(parse_ok_frame("[\"EVENT\",{}]").is_none());
        assert!(parse_ok_frame("[\"OK\"").is_none());
        assert!(parse_ok_frame("[\"OK\",5,true]").is_none());
        assert!(parse_ok_frame("[\"OK\",\"\",true]").is_none());
        assert!(parse_ok_frame("[\"OK\",\"id\",\"yes\"]").is_none());
        assert!(parse_ok_frame("[\"OK\",\"id\"]").is_none());
        let long = format!("[\"OK\",\"{}\",true]", "x".repeat(129));
        assert!(parse_ok_frame(&long).is_none());
        let max = format!("[\"OK\",\"{}\",true]", "x".repeat(128));
        assert!(parse_ok_frame(&max).is_some());
    }

    #[test]
    fn parse_ok_frame_bounds_the_id_in_utf16_code_units() {
        // 65 emoji = 130 UTF-16 units; JavaScript .length rejects it.
        let emoji = "😀".repeat(65);
        let frame = format!("[\"OK\",\"{emoji}\",true]");
        assert!(parse_ok_frame(&frame).is_none());
        let ok = "😀".repeat(64);
        assert!(parse_ok_frame(&format!("[\"OK\",\"{ok}\",true]")).is_some());
    }

    #[test]
    fn js_number_matches_json_stringify_formatting() {
        assert_eq!(js_number(0.0), "0");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(1059.0), "1059");
        assert_eq!(js_number(0.5), "0.5");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1e-7), "1e-7");
    }
}
