//! PhantomChat cards (OpenUI Lang), phantombot's half of the contract
//! (`src/channels/openui.ts`).
//!
//! A phantom may answer with an interactive card: a plain-text summary followed
//! by a fenced ```openui block in OpenUI Lang, drawn from the fixed "phantom
//! cards v1" component set. The PhantomChat app renders it; the wire stays an
//! ordinary text message, so nothing about encryption changes.
//!
//! THE GATE. Old apps would show the fence as raw source, so a phantom writes a
//! card only when the app on the other end said it can draw one. The app says so
//! with a `["caps", "openui:1"]` tag on the INNER (encrypted) kind-14 rumor of
//! every message it sends; relays never see it. A DM is gated on the sender's
//! latest message, a group on the latest message of EVERY human member. A member
//! we have not heard from counts as "cannot draw" (fail closed: a plain-text
//! reply is always readable, a card on an old app is not).
//!
//! ACTIONS run on the phantom's side, never in the browser. A button press or a
//! form submit comes back as a normal message from the person who pressed it:
//! readable text, then a last line `[openui-action:<base64 json>]` carrying the
//! structured values (see [`extract_card_action`]). It is exactly as trusted as
//! that person typing: the turn's tier comes from the sender, as for any other
//! message, and nothing here widens it.

use std::collections::HashMap;

use serde_json::Value;

use crate::js;

/// The capability an app advertises to say it can draw v1 cards.
pub const OPENUI_CAP: &str = "openui:1";

/// The fence info string a card uses.
pub const OPENUI_FENCE_LANG: &str = "openui";

/// Largest action payload we accept (bytes of JSON). Anything bigger is ignored.
const MAX_ACTION_JSON_BYTES: usize = 4096;
/// Most form values we read from one action, and the longest value.
const MAX_ACTION_VALUES: usize = 32;
const MAX_ACTION_VALUE_CHARS: usize = 1000;

/// `String.prototype.trim`: ECMAScript white space and line terminators (the
/// same predicate `crate::js::trim` uses, exposed for `trim_end` here).
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `String.prototype.trimEnd`.
fn trim_end(s: &str) -> &str {
    s.trim_end_matches(js_space)
}

/// UTF-16 code-unit length (`String.prototype.length`).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` on UTF-16 code units.
fn slice_utf16(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// `const clip = (s, n) => (s.length > n ? s.slice(0, n) + "…" : s)`.
fn clip(s: &str, n: usize) -> String {
    if utf16_len(s) > n {
        format!("{}…", slice_utf16(s, n))
    } else {
        s.to_string()
    }
}

/// `hasOpenUiCap(rumor.tags)` over the rumor's own tag list: the capability a
/// sending app advertises on the INNER (encrypted) kind-14 rumor.
pub fn has_open_ui_cap_tags(tags: &[Vec<String>]) -> bool {
    tags.iter().any(|t| {
        t.first().map(String::as_str) == Some("caps") && t.iter().skip(1).any(|v| v == OPENUI_CAP)
    })
}

/// Does this rumor say the sending app can draw v1 cards?
///
/// `tags` is the rumor's tag list as JSON (an array of arrays); anything that is
/// not an array, or a tag that is not an array, is skipped.
pub fn has_open_ui_cap(tags: Option<&Value>) -> bool {
    let Some(Value::Array(items)) = tags else {
        return false;
    };
    items.iter().any(|t| match t {
        Value::Array(parts) => {
            parts.first().and_then(Value::as_str) == Some("caps")
                && parts.iter().skip(1).any(|v| v.as_str() == Some(OPENUI_CAP))
        }
        _ => false,
    })
}

/// A card button press or form submit, as the app reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardAction {
    pub kind: CardActionKind,
    /// The button's action id, or the form's id. Phantom-chosen, opaque here.
    pub action: String,
    /// The button label or submit label the person saw.
    pub label: Option<String>,
    /// The card's title, when the app knew it.
    pub card: Option<String>,
    /// Form field values by field name (forms only), in the app's order.
    pub values: Option<Vec<(String, ActionValue)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardActionKind {
    Button,
    Form,
}

impl CardActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardActionKind::Button => "button",
            CardActionKind::Form => "form",
        }
    }
}

/// A form value: string or boolean, the only two shapes accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionValue {
    Str(String),
    Bool(bool),
}

impl ActionValue {
    pub(crate) fn to_json(&self) -> String {
        match self {
            ActionValue::Str(s) => js_json_string(s),
            ActionValue::Bool(b) => b.to_string(),
        }
    }
}

/// `JSON.stringify` for a string: the escaped form, quotes included.
fn js_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Base64 (RFC 4648; no base64 crate in Cargo.lock)
// ---------------------------------------------------------------------------

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// `Buffer.from(s, "base64")`: lenient. Characters outside the alphabet are
/// dropped and decoding stops at the first `=`; missing padding is tolerated.
fn base64_decode(s: &str) -> Vec<u8> {
    let mut vals: Vec<u8> = Vec::with_capacity(s.len());
    for b in s.bytes() {
        if b == b'=' {
            break;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let clen = chunk.len();
        if clen == 1 {
            break;
        }
        let b0 = chunk[0] as u32;
        let b1 = chunk[1] as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let b3 = *chunk.get(3).unwrap_or(&0) as u32;
        let packed = (b0 << 18) | (b1 << 12) | (b2 << 6) | b3;
        out.push(((packed >> 16) & 0xFF) as u8);
        if clen > 2 {
            out.push(((packed >> 8) & 0xFF) as u8);
        }
        if clen > 3 {
            out.push((packed & 0xFF) as u8);
        }
    }
    out
}

/// Does the text hold a `[openui-action:` marker line at all?
fn has_action_marker(text: &str) -> bool {
    text.contains("[openui-action:")
}

const ACTION_PREFIX: &str = "[openui-action:";

/// The action marker: the LAST line of the message text, `[openui-action:<b64>]`,
/// where `<b64>` is standard base64 of the action JSON. It rides in the text
/// because the text is the one thing every PhantomChat send path (relay, P2P,
/// offline queue) carries verbatim; the app hides the line in bubbles and
/// previews. Base64 keeps the app's Markdown parser from touching the JSON.
///
/// `/\n?\[openui-action:([A-Za-z0-9+/=]{4,8192})\][ \t]*$/` — the regex crate
/// cannot anchor `$` to end-of-input while scanning left to right, so the same
/// search is done by hand: the leftmost start position whose marker runs to the
/// end of the string wins.
struct MarkerMatch {
    /// Index the match starts at (includes the optional leading `\n`).
    start: usize,
    /// The captured base64 text.
    body: String,
}

fn base64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='
}

fn find_action_marker(text: &str) -> Option<MarkerMatch> {
    if !has_action_marker(text) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    while let Some(rel) = text[idx..].find(ACTION_PREFIX) {
        let j = idx + rel;
        // `\n?` is greedy: the leading newline joins the match when there is
        // one; the marker itself need not start a line.
        let body_start = j + ACTION_PREFIX.len();
        let mut end = body_start;
        while end < bytes.len() && base64_char(bytes[end]) {
            end += 1;
        }
        let run = end - body_start;
        if (4..=8192).contains(&run) && bytes.get(end) == Some(&b']') {
            // `[ \t]*$`: only spaces and tabs may follow, to the end of input.
            let tail = &text[end + 1..];
            if tail.chars().all(|c| c == ' ' || c == '\t') {
                return Some(MarkerMatch {
                    start: if j > 0 && bytes[j - 1] == b'\n' {
                        j - 1
                    } else {
                        j
                    },
                    body: text[body_start..end].to_string(),
                });
            }
        }
        idx = j + 1;
    }
    None
}

/// Encode an action as its marker line (used by tests and other clients).
///
/// `action` is an ordered member list: `JSON.stringify` writes an object's
/// members in insertion order, which a `serde_json::Value` object cannot
/// express (its map sorts). A nested object value is serialised by serde and so
/// comes out sorted; card actions are flat.
pub fn encode_card_action_marker(action: &[(String, Value)]) -> String {
    let members: Vec<String> = action
        .iter()
        .map(|(k, v)| {
            format!(
                "{}:{}",
                js_json_string(k),
                serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
            )
        })
        .collect();
    let json = format!("{{{}}}", members.join(","));
    format!("[openui-action:{}]", base64_encode(json.as_bytes()))
}

/// Split a message into its readable text and the card action its marker line
/// carries. A marker that is malformed, oversized or of an unknown version is
/// still REMOVED from the text (it is the app's plumbing, not the person's
/// words) but yields no action: the readable text reaches the phantom as an
/// ordinary message.
pub fn extract_card_action(text: &str) -> (String, Option<CardAction>) {
    let Some(m) = find_action_marker(text) else {
        return (text.to_string(), None);
    };
    let rest = trim_end(&text[..m.start]).to_string();
    let raw = String::from_utf8_lossy(&base64_decode(&m.body)).into_owned();
    let action = parse_card_action_json(&raw);
    (rest, action)
}

/// The readable words of a message: the text before any card-action marker
/// line (`channel.ts:702` strips the marker before anything else reads the
/// text, so commands, the coalescer and handoffs never see the app's plumbing).
pub fn strip_card_action(text: &str) -> &str {
    match find_action_marker(text) {
        Some(m) => trim_end(&text[..m.start]),
        None => text,
    }
}

/// A parsed JSON value that keeps object key order — JavaScript object
/// members stay in insertion order, while `serde_json::Value` sorts them
/// (the crate's `preserve_order` feature is off). Only the action payload needs
/// it, so it lives here rather than changing the map type for the whole engine.
///
/// Parsed by the small `JSON.parse` below rather than by serde, because three
/// JS-semantics edges decide whether an action is dropped and in what order its
/// values come out: a lone `\uD800` escape and an out-of-range number like
/// `1e400` are accepted by `JSON.parse` (serde rejects both), a duplicated
/// member collapses to the last value in the first position, and integer-like
/// keys enumerate first in ascending numeric order.
#[derive(Debug, Clone)]
enum OJson {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    /// An array: nothing here looks inside one, so the elements are dropped.
    Arr,
    Obj(Vec<(String, OJson)>),
}

/// Nesting cap for the action parser: an action payload is a flat object, and
/// recursion must be bounded so a hostile message cannot blow the stack.
const MAX_JSON_DEPTH: usize = 128;

/// Is `s` a JavaScript array-index key (`"0"`, `"1"`, … below 2^32-1)?
fn array_index(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 10 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    let n: u64 = s.parse().ok()?;
    (n < 4_294_967_295).then_some(n as u32)
}

/// JavaScript own-property enumeration order: integer-like keys first in
/// ascending numeric order, then the rest in insertion order. `Object.entries`
/// enumerates this way, so it decides which form values survive the cap and
/// the order they render in.
fn js_property_order<T>(entries: Vec<(String, T)>) -> Vec<(String, T)> {
    let mut indexed: Vec<(u32, (String, T))> = Vec::new();
    let mut rest: Vec<(String, T)> = Vec::new();
    for entry in entries {
        match array_index(&entry.0) {
            Some(n) => indexed.push((n, entry)),
            None => rest.push(entry),
        }
    }
    indexed.sort_by_key(|(n, _)| *n);
    let mut out: Vec<(String, T)> = indexed.into_iter().map(|(_, e)| e).collect();
    out.extend(rest);
    out
}

/// `JSON.parse` as the app's JS engine runs it, over the action payload:
/// object members keep their order with duplicates collapsed to the last value
/// in the first position; a lone surrogate escape becomes U+FFFD (a Rust string
/// cannot hold a lone surrogate, JS keeps it); `1e400` becomes infinity.
/// Anything `JSON.parse` rejects gives `None`.
struct JsonParser<'a> {
    text: &'a str,
    b: &'a [u8],
    i: usize,
    depth: usize,
}

fn parse_ojson(raw: &str) -> Option<OJson> {
    let mut p = JsonParser {
        text: raw,
        b: raw.as_bytes(),
        i: 0,
        depth: 0,
    };
    let v = p.parse_value()?;
    p.skip_ws();
    (p.i == p.b.len()).then_some(v)
}

impl<'a> JsonParser<'a> {
    /// JSON white space is only tab, line feed, carriage return and space.
    fn skip_ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn parse_value(&mut self) -> Option<OJson> {
        self.skip_ws();
        let c = *self.b.get(self.i)?;
        match c {
            b'"' => self.parse_string().map(OJson::Str),
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b't' => self.literal("true", OJson::Bool(true)),
            b'f' => self.literal("false", OJson::Bool(false)),
            b'n' => self.literal("null", OJson::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &str, value: OJson) -> Option<OJson> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Some(value)
        } else {
            None
        }
    }

    fn parse_number(&mut self) -> Option<OJson> {
        let start = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        match self.b.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.i += 1;
                while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            _ => return None,
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        // `1e400` parses to infinity here, as `JSON.parse` yields Infinity.
        let n: f64 = self.text[start..self.i].parse().ok()?;
        Some(OJson::Num(n))
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = *self.b.get(self.i)?;
            match c {
                b'"' => {
                    self.i += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.i += 1;
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi) {
                                // A high surrogate pairs with a following low
                                // surrogate escape; on its own it is a lone
                                // surrogate, kept as U+FFFD (JS keeps the lone
                                // code unit; a Rust string cannot hold one).
                                if self.b.get(self.i) == Some(&b'\\')
                                    && self.b.get(self.i + 1) == Some(&b'u')
                                {
                                    let save = self.i;
                                    self.i += 2;
                                    match self.hex4() {
                                        Some(lo) if (0xDC00..0xE000).contains(&lo) => {
                                            let cp =
                                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                        }
                                        _ => {
                                            self.i = save;
                                            out.push('\u{FFFD}');
                                        }
                                    }
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else if (0xDC00..0xE000).contains(&hi) {
                                out.push('\u{FFFD}');
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return None,
                    }
                }
                // A raw control character is not allowed in a JSON string.
                c if c < 0x20 => return None,
                _ => {
                    let ch = self.text[self.i..].chars().next()?;
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut n = 0u32;
        for _ in 0..4 {
            let c = *self.b.get(self.i)?;
            let d = match c {
                b'0'..=b'9' => (c - b'0') as u32,
                b'a'..=b'f' => (c - b'a' + 10) as u32,
                b'A'..=b'F' => (c - b'A' + 10) as u32,
                _ => return None,
            };
            n = n * 16 + d;
            self.i += 1;
        }
        Some(n)
    }

    fn parse_object(&mut self) -> Option<OJson> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        self.i += 1; // '{'
        let mut entries: Vec<(String, OJson)> = Vec::new();
        self.skip_ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            self.depth -= 1;
            return Some(OJson::Obj(Vec::new()));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.b.get(self.i) != Some(&b':') {
                return None;
            }
            self.i += 1;
            let value = self.parse_value()?;
            // A JS object keeps a duplicated member in its first position with
            // the last value; `Object.entries` enumerates unique keys only.
            match entries.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => entries.push((key, value)),
            }
            self.skip_ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Some(OJson::Obj(js_property_order(entries)));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self) -> Option<OJson> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        self.i += 1; // '['
        self.skip_ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            self.depth -= 1;
            return Some(OJson::Arr);
        }
        loop {
            self.parse_value()?;
            self.skip_ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Some(OJson::Arr);
                }
                _ => return None,
            }
        }
    }
}

/// Last occurrence wins, as `JSON.parse` leaves a duplicated member.
fn obj_get<'a>(o: &'a [(String, OJson)], key: &str) -> Option<&'a OJson> {
    o.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn as_str(v: &OJson) -> Option<&str> {
    match v {
        OJson::Str(s) => Some(s),
        _ => None,
    }
}

/// Validate an action payload (JSON text). `None` for anything unusable.
pub fn parse_card_action_json(raw: &str) -> Option<CardAction> {
    if raw.len() > MAX_ACTION_JSON_BYTES {
        return None;
    }
    let parsed = parse_ojson(raw)?;
    let OJson::Obj(o) = &parsed else {
        return None;
    };
    // `o.v !== 1`: a number equal to 1, nothing else.
    match obj_get(o, "v") {
        Some(OJson::Num(n)) if *n == 1.0 => {}
        _ => return None,
    }
    let kind = match obj_get(o, "kind").and_then(as_str) {
        Some("button") => CardActionKind::Button,
        Some("form") => CardActionKind::Form,
        _ => return None,
    };
    let action_raw = obj_get(o, "action").and_then(as_str)?;
    let action_trimmed = js::trim(action_raw);
    if action_trimmed.is_empty() {
        return None;
    }
    let field = |k: &str| -> Option<String> {
        let v = js::trim(obj_get(o, k).and_then(as_str)?);
        (!v.is_empty()).then(|| clip(v, 200))
    };
    let mut out = CardAction {
        kind,
        action: clip(action_trimmed, 200),
        label: field("label"),
        card: field("card"),
        values: None,
    };
    if kind == CardActionKind::Form {
        if let Some(OJson::Obj(vals)) = obj_get(o, "values") {
            let mut values: Vec<(String, ActionValue)> = Vec::new();
            let mut n = 0usize;
            for (k, v) in vals {
                if n >= MAX_ACTION_VALUES {
                    break;
                }
                let key = clip(k, 100);
                let value = match v {
                    OJson::Str(s) => ActionValue::Str(clip(s, MAX_ACTION_VALUE_CHARS)),
                    OJson::Bool(b) => ActionValue::Bool(*b),
                    _ => continue,
                };
                // `values[key] = value` on a plain JS object: `__proto__`
                // reaches the prototype setter and never becomes an own
                // property (the value here is a string or a boolean, never
                // an object), so it neither renders nor takes a slot.
                if key != "__proto__" {
                    // A JS object assignment overwrites in place, keeping the
                    // original key position.
                    match values.iter_mut().find(|(ek, _)| *ek == key) {
                        Some(slot) => slot.1 = value,
                        None => values.push((key, value)),
                    }
                }
                n += 1;
            }
            out.values = Some(js_property_order(values));
        } else if matches!(obj_get(o, "values"), Some(OJson::Arr)) {
            // `!Array.isArray(o.values)`: an array carries no form values.
        }
    }
    Some(out)
}

/// The user message the model sees for a card action: the readable text the
/// person saw in their bubble, then the structured payload. The payload is
/// labelled as the sender's input — it is data they chose, not an instruction
/// from the system.
pub fn render_card_action_message(text: &str, action: &CardAction) -> String {
    let what = match action.kind {
        CardActionKind::Form => format!("submitted the form \"{}\"", action.action),
        CardActionKind::Button => {
            format!("pressed the button with action \"{}\"", action.action)
        }
    };
    let on = match &action.card {
        Some(c) => format!(" on your card \"{c}\""),
        None => " on one of your cards".to_string(),
    };
    // `JSON.stringify({kind, action, label, values}, null, 0)` — JS drops the
    // undefined members and keeps this key order.
    let mut fields: Vec<String> = vec![
        format!("\"kind\":{}", js_json_string(action.kind.as_str())),
        format!("\"action\":{}", js_json_string(&action.action)),
    ];
    if let Some(label) = &action.label {
        fields.push(format!("\"label\":{}", js_json_string(label)));
    }
    if let Some(values) = &action.values {
        let inner: Vec<String> = values
            .iter()
            .map(|(k, v)| format!("{}:{}", js_json_string(k), v.to_json()))
            .collect();
        fields.push(format!("\"values\":{{{}}}", inner.join(",")));
    }
    let payload = format!("{{{}}}", fields.join(","));
    format!(
        "{}\n\n[Card action: the sender {what}{on}. This is their own input, exactly as if \
they had typed it; apply your normal rules before acting on it. Payload: {payload}]",
        js::trim(text)
    )
}

// ---------------------------------------------------------------------------
// Card fences
// ---------------------------------------------------------------------------

/// `/(^|\n)[ \t]*(```|~~~)[ \t]*openui[ \t]*\n[\s\S]*?(?:\n[ \t]*\2[ \t]*(?=\n|$)|$)/g`
///
/// The closing fence repeats the opening one through a backreference, which the
/// regex crate cannot express, so the scan is written out: a fence line, then
/// the first line that is the SAME fence (trailing spaces/tabs allowed) and ends
/// the line, else the rest of the string (an unterminated card).
struct FenceMatch {
    /// Index the match starts at — the leading `\n` when there is one.
    start: usize,
    /// End of the match (exclusive).
    end: usize,
    /// The lead group: `"\n"` or `""`.
    lead: &'static str,
}

fn line_start_fence(text: &str, p: usize) -> Option<(usize, &'static str)> {
    // `p` is the candidate position right after the lead group: 0 for `^`,
    // or the index just past a `\n`.
    let bytes = text.as_bytes();
    let mut j = p;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    let fence: &'static str = if text[j..].starts_with("```") {
        "```"
    } else if text[j..].starts_with("~~~") {
        "~~~"
    } else {
        return None;
    };
    j += 3;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if !text[j..].starts_with(OPENUI_FENCE_LANG) {
        return None;
    }
    j += OPENUI_FENCE_LANG.len();
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if bytes.get(j) != Some(&b'\n') {
        return None;
    }
    Some((j + 1, fence))
}

/// First closing fence line for `fence` at or after `from`; returns the end of
/// the match (after the fence and its trailing spaces/tabs, before the newline).
fn find_close(text: &str, fence: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        let nl = text[i..].find('\n')?;
        let p = i + nl + 1;
        let mut j = p;
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if text[j..].starts_with(fence) {
            j += fence.len();
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j == bytes.len() || bytes[j] == b'\n' {
                return Some(j);
            }
        }
        i = p;
    }
    None
}

fn find_fences(text: &str) -> Vec<FenceMatch> {
    let bytes = text.as_bytes();
    let mut out: Vec<FenceMatch> = Vec::new();
    // Candidate positions: 0 (lead "") then each position after a `\n`.
    let mut candidates: Vec<(usize, &'static str, usize)> = vec![(0, "", 0)];
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            candidates.push((i + 1, "\n", i));
        }
    }
    let mut next_candidate = 0usize;
    while next_candidate < candidates.len() {
        let (p, lead, start) = candidates[next_candidate];
        match line_start_fence(text, p) {
            Some((body_start, fence)) => {
                let end = find_close(text, fence, body_start).unwrap_or(bytes.len());
                out.push(FenceMatch { start, end, lead });
                // JS `replace` resumes at the end of the match.
                next_candidate = candidates
                    .iter()
                    .position(|(c, _, _)| *c >= end)
                    .unwrap_or(candidates.len());
            }
            None => next_candidate += 1,
        }
    }
    out
}

/// Does this text hold a card fence?
pub fn has_open_ui_card(text: &str) -> bool {
    if !text.contains("openui") {
        return false;
    }
    !find_fences(text).is_empty()
}

/// Remove every ```openui card from a reply, keeping the text around it. For
/// anywhere a card cannot be drawn: a spoken reply, Telegram, an app without the
/// capability. An unterminated card (a reply cut off mid-fence) is removed to
/// the end. The summary the phantom wrote above the card is what remains.
pub fn strip_open_ui_cards(text: &str) -> String {
    if !has_open_ui_card(text) {
        return text.to_string();
    }
    let matches = find_fences(text);
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    for m in &matches {
        out.push_str(&text[at..m.start]);
        out.push_str(m.lead);
        at = m.end;
    }
    out.push_str(&text[at..]);
    // `out.replace(/\n{3,}/g, "\n\n").trim()`
    let collapsed = collapse_newlines(&out);
    js::trim(&collapsed).to_string()
}

fn collapse_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = 0usize;
    for c in s.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Capability tracker
// ---------------------------------------------------------------------------

/// Who in which conversation can draw cards, by their LATEST message. Keyed by
/// conversation so a person's DM and their groups are judged separately (they
/// may use a different device in each). Bounded: an entry per (conversation,
/// sender) we heard from, trimmed oldest-first past `max_conversations`.
pub struct CardCapabilityTracker {
    max_conversations: usize,
    order: Vec<String>,
    by_conversation: HashMap<String, HashMap<String, (f64, bool)>>,
}

impl CardCapabilityTracker {
    pub fn new() -> Self {
        Self::with_max_conversations(500)
    }

    pub fn with_max_conversations(max_conversations: usize) -> Self {
        Self {
            max_conversations,
            order: Vec::new(),
            by_conversation: HashMap::new(),
        }
    }

    /// Note one message: `at` is its own instant (ms); an older one never
    /// overrides a newer one.
    pub fn record(&mut self, conversation_id: &str, sender_hex: &str, ok: bool, at: f64) {
        if !self.by_conversation.contains_key(conversation_id) {
            self.by_conversation
                .insert(conversation_id.to_string(), HashMap::new());
            self.order.push(conversation_id.to_string());
            if self.by_conversation.len() > self.max_conversations {
                // JS Map keeps insertion order: the first key is the oldest.
                if !self.order.is_empty() {
                    let oldest = self.order.remove(0);
                    self.by_conversation.remove(&oldest);
                }
                // A cap of 0 evicts the entry that just arrived; JS leaves the
                // fresh Map orphaned and stores nothing, so do the same.
                if !self.by_conversation.contains_key(conversation_id) {
                    return;
                }
            }
        }
        let k = sender_hex.to_lowercase();
        let m = self.by_conversation.get_mut(conversation_id).unwrap();
        let replace = match m.get(&k) {
            Some((prev_at, _)) => at >= *prev_at,
            None => true,
        };
        if replace {
            m.insert(k, (at, ok));
        }
    }

    /// True only when every listed person's latest message here said `openui:1`.
    pub fn all_can(&self, conversation_id: &str, human_hexes: &[String]) -> bool {
        if human_hexes.is_empty() {
            return false;
        }
        let Some(m) = self.by_conversation.get(conversation_id) else {
            return false;
        };
        human_hexes
            .iter()
            .all(|h| matches!(m.get(&h.to_lowercase()), Some((_, true))))
    }
}

impl Default for CardCapabilityTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_caps_from_the_rumor_tags_any_position_after_the_name() {
        assert!(has_open_ui_cap(Some(&json!([["caps", "openui:1"]]))));
        assert!(has_open_ui_cap(Some(&json!([
            ["p", "x"],
            ["caps", "other:3", "openui:1"]
        ]))));
        assert!(!has_open_ui_cap(Some(&json!([["caps", "openui:2"]]))));
        assert!(!has_open_ui_cap(Some(&json!([["v", "openui:1"]]))));
        assert!(!has_open_ui_cap(None));
        assert!(!has_open_ui_cap(Some(&json!("caps"))));
    }

    /// An ordered action object, as the app writes it.
    fn members(pairs: &[(&str, Value)]) -> Vec<(String, Value)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn msg(pairs: &[(&str, Value)], readable: &str) -> String {
        format!("{readable}\n{}", encode_card_action_marker(&members(pairs)))
    }

    #[test]
    fn a_button_press_removes_the_marker_and_reads_the_action() {
        let r = extract_card_action(&msg(
            &[
                ("v", json!(1)),
                ("kind", json!("button")),
                ("action", json!("promote")),
                ("label", json!("Promote")),
            ],
            "▸ Promote",
        ));
        assert_eq!(r.0, "▸ Promote");
        assert_eq!(
            r.1,
            Some(CardAction {
                kind: CardActionKind::Button,
                action: "promote".into(),
                label: Some("Promote".into()),
                card: None,
                values: None,
            })
        );
    }

    #[test]
    fn a_form_keeps_only_string_and_boolean_values_bounded() {
        // Built as text so the member ORDER is the app's, as in JavaScript.
        let mut values = String::from("{\"env\":\"dev\",\"ok\":true,\"n\":3,\"o\":{\"x\":1}");
        for i in 0..50 {
            values.push_str(&format!(",\"f{i}\":\"v\""));
        }
        values.push('}');
        let payload = format!("{{\"v\":1,\"kind\":\"form\",\"action\":\"f\",\"values\":{values}}}");
        // The marker carries the payload verbatim, order included.
        let text = format!(
            "▸ Promote\n[openui-action:{}]",
            base64_encode(payload.as_bytes())
        );
        let a = extract_card_action(&text).1.unwrap();
        let vals = a.values.unwrap();
        let get = |k: &str| vals.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        assert_eq!(get("env"), Some(ActionValue::Str("dev".into())));
        assert_eq!(get("ok"), Some(ActionValue::Bool(true)));
        assert_eq!(get("n"), None);
        assert_eq!(get("o"), None);
        assert_eq!(vals.len(), 32);
    }

    #[test]
    fn malformed_unknown_version_and_oversized_payloads_give_no_action_but_remove_the_marker() {
        let bads = vec![
            "▸ x\n[openui-action:bm9wZQ==]".to_string(), // "nope"
            msg(
                &[
                    ("v", json!(2)),
                    ("kind", json!("button")),
                    ("action", json!("x")),
                ],
                "▸ x",
            ),
            msg(
                &[
                    ("v", json!(1)),
                    ("kind", json!("exec")),
                    ("action", json!("x")),
                ],
                "▸ x",
            ),
            msg(
                &[
                    ("v", json!(1)),
                    ("kind", json!("button")),
                    ("action", json!("")),
                ],
                "▸ x",
            ),
            msg(
                &[
                    ("v", json!(1)),
                    ("kind", json!("button")),
                    ("action", json!("x")),
                    ("label", json!("y".repeat(5000))),
                ],
                "▸ x",
            ),
        ];
        for bad in bads {
            let r = extract_card_action(&bad);
            assert!(r.1.is_none(), "unexpected action for {bad:?}");
            assert!(!r.0.contains("openui-action"), "marker left in {:?}", r.0);
        }
    }

    #[test]
    fn a_marker_may_start_mid_line_and_still_must_end_the_message() {
        // `\n?` is greedy, so the newline joins the match when there is one —
        // but a marker with no newline before it still matches.
        let r = extract_card_action(&format!(
            "é 🙂{}",
            encode_card_action_marker(&members(&[
                ("v", json!(1)),
                ("kind", json!("button")),
                ("action", json!("ok")),
            ]))
        ));
        assert_eq!(r.0, "é 🙂");
        assert_eq!(r.1.unwrap().action, "ok");
        let r = extract_card_action("x[openui-action:AAAA]");
        assert_eq!(r, ("x".to_string(), None));
    }

    #[test]
    fn an_array_values_field_carries_no_form_values() {
        let raw = r#"{"v":1,"kind":"form","action":"f","values":[1,2]}"#;
        let a = parse_card_action_json(raw).unwrap();
        assert_eq!(a.kind, CardActionKind::Form);
        assert_eq!(a.values, None);
        // A duplicated member keeps the last value, as JSON.parse leaves it.
        let dup = r#"{"v":1,"kind":"button","kind":"form","action":"x"}"#;
        assert_eq!(
            parse_card_action_json(dup).unwrap().kind,
            CardActionKind::Form
        );
    }

    #[test]
    fn two_cards_in_one_reply_are_both_removed() {
        let t = "A\n```openui\nx\n```\nB\n```openui\ny\n```\nC";
        assert_eq!(strip_open_ui_cards(t), "A\n\nB\n\nC");
    }

    #[test]
    fn only_a_last_line_marker_counts_and_plain_text_is_untouched() {
        let mid =
            "[openui-action:eyJ2IjoxLCJraW5kIjoiYnV0dG9uIiwiYWN0aW9uIjoieCJ9]\nthen more text";
        assert_eq!(extract_card_action(mid), (mid.to_string(), None));
        assert_eq!(extract_card_action("plain"), ("plain".to_string(), None));
    }

    #[test]
    fn the_model_message_says_it_is_the_senders_input_and_nothing_has_run() {
        let m = render_card_action_message(
            "▸ Promote",
            &CardAction {
                kind: CardActionKind::Button,
                action: "promote".into(),
                label: Some("Promote".into()),
                card: None,
                values: None,
            },
        );
        assert!(m.starts_with("▸ Promote"));
        assert!(m.contains("pressed the button with action \"promote\""));
        assert!(m.contains("exactly as if they had typed it"));
        assert!(m.contains(
            "Payload: {\"kind\":\"button\",\"action\":\"promote\",\"label\":\"Promote\"}]"
        ));
    }

    #[test]
    fn form_message_payload_keeps_key_order_and_drops_absent_members() {
        let m = render_card_action_message(
            "Choices:",
            &CardAction {
                kind: CardActionKind::Form,
                action: "deploy".into(),
                label: None,
                card: Some("Deploys".into()),
                values: Some(vec![
                    ("env".into(), ActionValue::Str("dev".into())),
                    ("yes".into(), ActionValue::Bool(true)),
                ]),
            },
        );
        assert!(m.contains(
            "Payload: {\"kind\":\"form\",\"action\":\"deploy\",\"values\":{\"env\":\"dev\",\"yes\":true}}]"
        ));
        assert!(m.contains("submitted the form \"deploy\" on your card \"Deploys\""));
    }

    #[test]
    fn strip_drops_the_card_and_keeps_the_summary_and_other_code() {
        let t = "Summary here.\n\n```openui\nroot = Card(\"x\", [])\n```\n\nAfter.\n\n```ts\nconst a = 1\n```";
        let s = strip_open_ui_cards(t);
        assert!(s.contains("Summary here."));
        assert!(s.contains("After."));
        assert!(s.contains("```ts\nconst a = 1\n```"));
        assert!(!s.contains("root = Card"));
        assert!(has_open_ui_card(t));
        assert!(!has_open_ui_card(&s));
    }

    #[test]
    fn an_unterminated_card_is_removed_to_the_end() {
        assert_eq!(
            strip_open_ui_cards("Hi.\n```openui\nroot = Card(\"x\""),
            "Hi."
        );
    }

    #[test]
    fn a_card_at_the_very_start_and_tilde_fences() {
        assert_eq!(
            strip_open_ui_cards("~~~openui\nroot = Card(\"x\", [])\n~~~\nbye"),
            "bye"
        );
    }

    #[test]
    fn text_without_a_card_is_returned_untouched() {
        let t = "The word openui in prose.\n\n\n\nKeeps its spacing.";
        assert_eq!(strip_open_ui_cards(t), t);
    }

    #[test]
    fn every_human_must_have_said_openui_1_in_their_latest_message_here() {
        let mut t = CardCapabilityTracker::new();
        t.record("g", "A", true, 100.0);
        assert!(t.all_can("g", &["a".to_string()]));
        assert!(!t.all_can("g", &["a".into(), "b".into()])); // b never heard from
        t.record("g", "b", true, 50.0);
        assert!(t.all_can("g", &["a".into(), "b".into()]));
        t.record("g", "a", false, 200.0); // a switched to an old phone
        assert!(!t.all_can("g", &["a".into(), "b".into()]));
        t.record("g", "a", true, 150.0); // a late backlog entry cannot reopen it
        assert!(!t.all_can("g", &["a".into(), "b".into()]));
        assert!(!t.all_can("other", &["a".into()])); // per conversation
        assert!(!t.all_can("g", &[]));
    }

    #[test]
    fn tracker_evicts_the_oldest_conversation_past_the_cap() {
        let mut t = CardCapabilityTracker::with_max_conversations(2);
        t.record("one", "a", true, 1.0);
        t.record("two", "a", true, 2.0);
        t.record("three", "a", true, 3.0);
        assert!(!t.all_can("one", &["a".into()]));
        assert!(t.all_can("two", &["a".into()]));
        assert!(t.all_can("three", &["a".into()]));
    }

    #[test]
    fn a_duplicated_form_value_counts_once_and_keeps_the_first_position() {
        let mut values = String::from("{\"k0\":\"a\",\"k0\":\"b\"");
        for i in 1..32 {
            values.push_str(&format!(",\"k{i}\":\"v\""));
        }
        values.push('}');
        let raw = format!("{{\"v\":1,\"kind\":\"form\",\"action\":\"f\",\"values\":{values}}}");
        let vals = parse_card_action_json(&raw).unwrap().values.unwrap();
        assert_eq!(vals.len(), 32);
        assert_eq!(vals[0], ("k0".into(), ActionValue::Str("b".into())));
        assert!(vals.iter().any(|(k, _)| k == "k31"));
        // Collapse happens before the type filter: a duplicate whose LAST
        // value is filtered leaves nothing behind, as JSON.parse leaves it.
        let shadowed =
            r#"{"v":1,"kind":"form","action":"f","values":{"b":{},"b":true,"env":true,"env":{}}}"#;
        let vals = parse_card_action_json(shadowed).unwrap().values.unwrap();
        assert_eq!(vals, vec![("b".into(), ActionValue::Bool(true))]);
    }

    #[test]
    fn form_values_enumerate_integer_like_keys_first_as_js_does() {
        let raw = r#"{"v":1,"kind":"form","action":"f","values":{"z":"1","2":"2","1":"3"}}"#;
        let vals = parse_card_action_json(raw).unwrap().values.unwrap();
        let keys: Vec<&str> = vals.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["1", "2", "z"]);
    }

    #[test]
    fn json_parse_edges_serde_refuses_keep_the_action() {
        // A lone surrogate escape: JS returns the action (and keeps the lone
        // code unit); Rust strings cannot hold one, so it is U+FFFD.
        let lone = "{\"v\":1,\"kind\":\"button\",\"action\":\"x\",\"label\":\"\\ud800\"}";
        let a = parse_card_action_json(lone).unwrap();
        assert_eq!(a.action, "x");
        assert_eq!(a.label, Some("\u{FFFD}".to_string()));
        // A surrogate PAIR is one character, as in JS.
        let pair = "{\"v\":1,\"kind\":\"button\",\"action\":\"x\",\"label\":\"\\ud83d\\ude00\"}";
        assert_eq!(
            parse_card_action_json(pair).unwrap().label,
            Some("😀".to_string())
        );
        // `1e400` is Infinity in JS, so the payload still parses.
        let big = r#"{"v":1,"kind":"button","action":"x","zzz":1e400}"#;
        assert_eq!(parse_card_action_json(big).unwrap().action, "x");
        // A rejected payload still fails.
        assert!(parse_card_action_json(r#"{"v":1,"kind":"button","action":"x",}"#).is_none());
        assert!(parse_card_action_json(r#"{"v":1,"kind":"button","action":"x"} y"#).is_none());
    }

    #[test]
    fn the_encoded_marker_keeps_the_members_in_js_order() {
        let marker = encode_card_action_marker(&members(&[
            ("v", json!(1)),
            ("kind", json!("button")),
            ("action", json!("x")),
        ]));
        assert_eq!(
            marker,
            "[openui-action:eyJ2IjoxLCJraW5kIjoiYnV0dG9uIiwiYWN0aW9uIjoieCJ9]"
        );
    }

    #[test]
    fn a_zero_conversation_cap_stores_nothing_and_does_not_panic() {
        let mut t = CardCapabilityTracker::with_max_conversations(0);
        t.record("g", "a", true, 1.0);
        assert!(!t.all_can("g", &["a".into()]));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_decode("Zm9vYmFy"), b"foobar");
    }

    #[test]
    fn the_depth_cap_counts_nesting_not_total_containers() {
        // 127 sibling `{}` in an array plus more below: JSON.parse accepts it
        // (nesting depth 3), so the action must survive.
        let mut junk = String::new();
        for _ in 0..130 {
            if !junk.is_empty() {
                junk.push(',');
            }
            junk.push_str("{}");
        }
        let payload = format!(r#"{{"v":1,"kind":"button","action":"x","junk":[{junk}]}}"#);
        let a = parse_card_action_json(&payload).expect("many sibling objects");
        assert_eq!(a.action, "x");

        // A form whose 130 object-valued fields are all filtered out still
        // keeps the one string field that follows them.
        let mut vals = String::new();
        for i in 0..130 {
            if !vals.is_empty() {
                vals.push(',');
            }
            vals.push_str(&format!(r#""f{i}":{{}}"#));
        }
        let payload =
            format!(r#"{{"v":1,"kind":"form","action":"f","values":{{{vals},"ok":"y"}}}}"#);
        let a = parse_card_action_json(&payload).expect("many sibling values");
        assert_eq!(
            a.values,
            Some(vec![("ok".to_string(), ActionValue::Str("y".into()))])
        );

        // ... while genuinely deep nesting still stops (no stack overflow).
        let deep = format!(
            r#"{{"v":1,"kind":"button","action":"x","d":{}1{}}}"#,
            "[".repeat(4000),
            "]".repeat(4000)
        );
        assert!(parse_card_action_json(&deep).is_none());
    }

    #[test]
    fn a_proto_named_form_field_is_not_an_own_property_in_js() {
        let text = msg(
            &[
                ("v", json!(1)),
                ("kind", json!("form")),
                ("action", json!("f")),
                ("values", json!({"__proto__": "x", "ok": "y"})),
            ],
            "▸ f",
        );
        let a = extract_card_action(&text).1.unwrap();
        assert_eq!(
            a.values,
            Some(vec![("ok".to_string(), ActionValue::Str("y".into()))])
        );
    }
}
