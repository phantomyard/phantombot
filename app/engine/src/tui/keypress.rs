//! Ink's input decoding (`ink@6.8.0`: `input-parser`, `parse-keypress` and
//! `useInput`'s `handleData`), R8b.
//!
//! The driver reads raw bytes from the terminal; every screen's handler
//! expects the pair Ink's `useInput` hands it: the `input` string and the
//! `Key` struct ([`InkKey`], shared with [`super::stable_input`]). This module
//! is the whole translation, from the raw chunk to that pair, ported from the
//! ink 6.8.0 build the TS TUI ships (`bun.lock`: `ink@6.8.0`).
//!
//! Three layers, each its own step:
//!
//! 1. [`InputParser`] is `createInputParser`: one stdin chunk becomes input
//!    events — runs of plain text stay whole (a paste), escape sequences
//!    stand alone, and an incomplete sequence at the end of the chunk stays
//!    PENDING until the next chunk or [`InputParser::flush_pending_escape`]
//!    (Ink flushes on the next macrotask, so a lone `ESC` still reads as the
//!    escape key).
//! 2. [`parse_keypress`] is `parseKeypress`: one input event becomes a
//!    [`Keypress`] — the legacy xterm/vt220 sequences, plus the kitty
//!    keyboard protocol the boot bracket enables with
//!    [`super::terminal::KITTY_PUSH`].
//! 3. [`decode_input`] is `useInput`'s `handleData`: a [`Keypress`] becomes
//!    the `(input, key)` pair. It carries Ink's quirks verbatim — `meta` is
//!    also true for a bare escape and for option-modified keys, `shift` is
//!    true for a lone uppercase character, and a named key (arrows, tab, …)
//!    passes an empty `input`.
//!
//! Nothing here owns a stream: the driver hands in chunks and applies the
//! pending-escape flush itself.

use std::sync::OnceLock;

use regex::Regex;

use super::stable_input::InkKey;

// ---------------------------------------------------------------------------
// Kitty keyboard modifier bits (`kittyModifiers` in `kitty-keyboard.js`)
// ---------------------------------------------------------------------------

const KITTY_SHIFT: i64 = 1;
const KITTY_ALT: i64 = 2;
const KITTY_CTRL: i64 = 4;
const KITTY_SUPER: i64 = 8;
const KITTY_HYPER: i64 = 16;
const KITTY_META: i64 = 32;
const KITTY_CAPS_LOCK: i64 = 64;
const KITTY_NUM_LOCK: i64 = 128;

/// The key event type of the kitty keyboard protocol (`eventType`). Legacy
/// sequences carry none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Press,
    Repeat,
    Release,
}

// ---------------------------------------------------------------------------
// The input parser (`createInputParser`)
// ---------------------------------------------------------------------------

/// Splits raw stdin chunks into input events (`createInputParser`).
#[derive(Debug, Default)]
pub struct InputParser {
    pending: String,
}

impl InputParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk: the complete input events it produced. A trailing
    /// incomplete escape sequence stays pending for the next chunk.
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        let combined = format!("{}{}", self.pending, chunk);
        let (events, pending) = parse_keypresses(&combined);
        self.pending = pending;
        events
    }

    /// `hasPendingEscape`: what is held back starts with an escape, so a
    /// flush would emit an escape key.
    pub fn has_pending_escape(&self) -> bool {
        self.pending.starts_with('\u{1b}')
    }

    /// `flushPendingEscape`: emit the held-back bytes as one input event, or
    /// `None` when nothing is pending.
    pub fn flush_pending_escape(&mut self) -> Option<String> {
        if !self.pending.starts_with('\u{1b}') {
            return None;
        }
        Some(std::mem::take(&mut self.pending))
    }

    /// Drop whatever is pending (`reset` on unmount).
    pub fn reset(&mut self) {
        self.pending.clear();
    }

    /// The bytes held back for the next chunk, if any.
    pub fn pending(&self) -> &str {
        &self.pending
    }
}

/// What one escape-sequence parse decided.
enum SeqOutcome {
    /// More bytes are needed before the sequence can be judged.
    Pending,
    /// The bytes are not a control sequence.
    Invalid,
    /// A complete sequence and the byte index just past it.
    Parsed(String, usize),
}

fn is_csi_parameter_byte(byte: u8) -> bool {
    (0x30..=0x3f).contains(&byte)
}

fn is_csi_intermediate_byte(byte: u8) -> bool {
    (0x20..=0x2f).contains(&byte)
}

fn is_csi_final_byte(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

fn parse_csi_sequence(input: &str, start: usize, prefix_len: usize) -> SeqOutcome {
    let payload_start = start + prefix_len + 1;
    let bytes = input.as_bytes();
    let mut index = payload_start;
    while index < bytes.len() {
        let byte = bytes[index];
        if is_csi_parameter_byte(byte) || is_csi_intermediate_byte(byte) {
            index += 1;
            continue;
        }
        // Preserve legacy terminal function-key sequences like ESC[[A and
        // ESC[[5~.
        if byte == b'[' && index == payload_start {
            index += 1;
            continue;
        }
        if is_csi_final_byte(byte) {
            return SeqOutcome::Parsed(input[start..index + 1].to_string(), index + 1);
        }
        return SeqOutcome::Invalid;
    }
    SeqOutcome::Pending
}

fn parse_ss3_sequence(input: &str, start: usize, prefix_len: usize) -> SeqOutcome {
    let next_index = start + prefix_len + 2;
    if next_index > input.len() {
        return SeqOutcome::Pending;
    }
    let final_byte = input.as_bytes()[next_index - 1];
    if !is_csi_final_byte(final_byte) {
        return SeqOutcome::Invalid;
    }
    SeqOutcome::Parsed(input[start..next_index].to_string(), next_index)
}

fn parse_control_sequence(input: &str, start: usize, prefix_len: usize) -> SeqOutcome {
    let at = start + prefix_len;
    let Some(&byte) = input.as_bytes().get(at) else {
        return SeqOutcome::Pending;
    };
    match byte {
        b'[' => parse_csi_sequence(input, start, prefix_len),
        b'O' => parse_ss3_sequence(input, start, prefix_len),
        _ => SeqOutcome::Invalid,
    }
}

/// `parseKeypresses`: split one buffer into events and a trailing pending
/// piece.
fn parse_keypresses(input: &str) -> (Vec<String>, String) {
    let mut events: Vec<String> = Vec::new();
    let mut index = 0usize;

    while index < input.len() {
        let Some(offset) = input[index..].find('\u{1b}') else {
            events.push(input[index..].to_string());
            return (events, String::new());
        };
        let escape_index = index + offset;
        if escape_index > index {
            events.push(input[index..escape_index].to_string());
        }
        if escape_index == input.len() - 1 {
            return (events, input[escape_index..].to_string());
        }

        match parse_control_sequence(input, escape_index, 1) {
            SeqOutcome::Pending => return (events, input[escape_index..].to_string()),
            SeqOutcome::Parsed(sequence, next_index) => {
                events.push(sequence);
                index = next_index;
                continue;
            }
            SeqOutcome::Invalid => {}
        }

        let next = input[escape_index + 1..].chars().next().unwrap_or('\u{1b}');
        if next == '\u{1b}' {
            if escape_index + 2 >= input.len() {
                return (events, input[escape_index..].to_string());
            }
            match parse_control_sequence(input, escape_index, 2) {
                SeqOutcome::Pending => return (events, input[escape_index..].to_string()),
                SeqOutcome::Parsed(sequence, next_index) => {
                    events.push(sequence);
                    index = next_index;
                    continue;
                }
                SeqOutcome::Invalid => {}
            }
            events.push(input[escape_index..escape_index + 2].to_string());
            index = escape_index + 2;
            continue;
        }

        // `parseEscapedCodePoint`: an escape plus the one code point it
        // prefixes (`ESC a`), kept whole.
        let end = escape_index + 1 + next.len_utf8();
        events.push(input[escape_index..end].to_string());
        index = end;
    }

    (events, String::new())
}

// ---------------------------------------------------------------------------
// `parseKeypress`
// ---------------------------------------------------------------------------

/// `parseKeypress`'s result, reduced to the fields `useInput` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keypress {
    /// The key's name: `up`, `return`, `escape`, a single letter, `space`, …
    /// (TS leaves `name` `undefined` when an escape sequence's code has no
    /// table entry; here it stays empty.)
    pub name: String,
    pub ctrl: bool,
    pub meta: bool,
    pub shift: bool,
    pub option: bool,
    pub super_: bool,
    pub hyper: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    /// Kitty keyboard protocol event type; `None` for legacy sequences.
    pub event_type: Option<EventType>,
    /// The bytes this keypress came from.
    pub sequence: String,
    pub is_kitty_protocol: bool,
    pub is_printable: bool,
    /// Kitty protocol text-as-codepoints; `None` when unreported.
    pub text: Option<String>,
}

/// One `useInput` call: the handler's `(input, key)` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedInput {
    pub input: String,
    pub key: InkKey,
}

/// `nonAlphanumericKeys`: the named keys that pass an EMPTY `input`.
pub const NON_ALPHANUMERIC_KEYS: [&str; 25] = [
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "up",
    "down",
    "right",
    "left",
    "clear",
    "end",
    "home",
    "insert",
    "delete",
    "pageup",
    "pagedown",
    "tab",
    "backspace",
];

fn meta_key_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\x1b)([a-zA-Z0-9])$").expect("metaKeyCodeRe"))
}

fn fn_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:\x1b+)(O|N|\[|\[\[)(?:(\d+)(?:;(\d+))?([~^$])|(?:1;)?(\d+)?([a-zA-Z]))")
            .expect("fnKeyRe")
    })
}

fn kitty_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\x1b\[(\d+)(?:;(\d+)(?::(\d+))?(?:;([\d:]+))?)?u$").expect("kittyKeyRe")
    })
}

fn kitty_special_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\x1b\[(\d+);(\d+):(\d+)([A-Za-z~])$").expect("kittySpecialKeyRe")
    })
}

fn is_valid_codepoint(codepoint: i64) -> bool {
    (0..=0x10_ffff).contains(&codepoint) && !(0xd8_00..=0xdf_ff).contains(&codepoint)
}

/// `safeFromCodePoint`: a valid code point as a string, `"?"` otherwise
/// (including `None`, JS's `NaN` from a failed `parseInt`).
fn safe_from_code_point(codepoint: Option<i64>) -> String {
    match codepoint {
        Some(cp) if is_valid_codepoint(cp) => char::from_u32(cp as u32)
            .map(String::from)
            .unwrap_or_else(|| "?".to_string()),
        _ => "?".to_string(),
    }
}

fn resolve_event_type(value: i64) -> EventType {
    match value {
        3 => EventType::Release,
        2 => EventType::Repeat,
        _ => EventType::Press,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct KittyModifiers {
    ctrl: bool,
    shift: bool,
    meta: bool,
    option: bool,
    super_: bool,
    hyper: bool,
    caps_lock: bool,
    num_lock: bool,
}

fn parse_kitty_modifiers(modifiers: i64) -> KittyModifiers {
    KittyModifiers {
        ctrl: modifiers & KITTY_CTRL != 0,
        shift: modifiers & KITTY_SHIFT != 0,
        meta: modifiers & KITTY_META != 0,
        option: modifiers & KITTY_ALT != 0,
        super_: modifiers & KITTY_SUPER != 0,
        hyper: modifiers & KITTY_HYPER != 0,
        caps_lock: modifiers & KITTY_CAPS_LOCK != 0,
        num_lock: modifiers & KITTY_NUM_LOCK != 0,
    }
}

fn kitty_codepoint_name(codepoint: i64) -> Option<&'static str> {
    Some(match codepoint {
        27 => "escape",
        9 => "tab",
        127 => "delete",
        8 => "backspace",
        57358 => "capslock",
        57359 => "scrolllock",
        57360 => "numlock",
        57361 => "printscreen",
        57362 => "pause",
        57363 => "menu",
        57376 => "f13",
        57377 => "f14",
        57378 => "f15",
        57379 => "f16",
        57380 => "f17",
        57381 => "f18",
        57382 => "f19",
        57383 => "f20",
        57384 => "f21",
        57385 => "f22",
        57386 => "f23",
        57387 => "f24",
        57388 => "f25",
        57389 => "f26",
        57390 => "f27",
        57391 => "f28",
        57392 => "f29",
        57393 => "f30",
        57394 => "f31",
        57395 => "f32",
        57396 => "f33",
        57397 => "f34",
        57398 => "f35",
        57399 => "kp0",
        57400 => "kp1",
        57401 => "kp2",
        57402 => "kp3",
        57403 => "kp4",
        57404 => "kp5",
        57405 => "kp6",
        57406 => "kp7",
        57407 => "kp8",
        57408 => "kp9",
        57409 => "kpdecimal",
        57410 => "kpdivide",
        57411 => "kpmultiply",
        57412 => "kpsubtract",
        57413 => "kpadd",
        57414 => "kpenter",
        57415 => "kpequal",
        57416 => "kpseparator",
        57417 => "kpleft",
        57418 => "kpright",
        57419 => "kpup",
        57420 => "kpdown",
        57421 => "kppageup",
        57422 => "kppagedown",
        57423 => "kphome",
        57424 => "kpend",
        57425 => "kpinsert",
        57426 => "kpdelete",
        57427 => "kpbegin",
        57428 => "mediaplay",
        57429 => "mediapause",
        57430 => "mediaplaypause",
        57431 => "mediareverse",
        57432 => "mediastop",
        57433 => "mediafastforward",
        57434 => "mediarewind",
        57435 => "mediatracknext",
        57436 => "mediatrackprevious",
        57437 => "mediarecord",
        57438 => "lowervolume",
        57439 => "raisevolume",
        57440 => "mutevolume",
        57441 => "leftshift",
        57442 => "leftcontrol",
        57443 => "leftalt",
        57444 => "leftsuper",
        57445 => "lefthyper",
        57446 => "leftmeta",
        57447 => "rightshift",
        57448 => "rightcontrol",
        57449 => "rightalt",
        57450 => "rightsuper",
        57451 => "righthyper",
        57452 => "rightmeta",
        57453 => "isoLevel3Shift",
        57454 => "isoLevel5Shift",
        _ => return None,
    })
}

fn kitty_special_letter_key(terminator: char) -> Option<&'static str> {
    Some(match terminator {
        'A' => "up",
        'B' => "down",
        'C' => "right",
        'D' => "left",
        'E' => "clear",
        'F' => "end",
        'H' => "home",
        'P' => "f1",
        'Q' => "f2",
        'R' => "f3",
        'S' => "f4",
        _ => return None,
    })
}

fn kitty_special_number_key(number: i64) -> Option<&'static str> {
    Some(match number {
        2 => "insert",
        3 => "delete",
        5 => "pageup",
        6 => "pagedown",
        7 => "home",
        8 => "end",
        11 => "f1",
        12 => "f2",
        13 => "f3",
        14 => "f4",
        15 => "f5",
        17 => "f6",
        18 => "f7",
        19 => "f8",
        20 => "f9",
        21 => "f10",
        23 => "f11",
        24 => "f12",
        _ => return None,
    })
}

fn parse_kitty_keypress(s: &str) -> Option<Keypress> {
    let caps = kitty_key_re().captures(s)?;
    let codepoint: i64 = caps[1].parse().ok()?;
    let modifiers = match caps.get(2) {
        Some(m) => (m.as_str().parse::<i64>().ok()? - 1).max(0),
        None => 0,
    };
    let event_type: i64 = caps
        .get(3)
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .unwrap_or(1);
    let text_field = caps.get(4).map(|m| m.as_str());
    if !is_valid_codepoint(codepoint) {
        return None;
    }
    let text = text_field.map(|field| {
        field
            .split(':')
            .map(|cp| safe_from_code_point(cp.parse::<i64>().ok()))
            .collect::<String>()
    });
    let (name, is_printable) = if codepoint == 32 {
        ("space".to_string(), true)
    } else if codepoint == 13 {
        ("return".to_string(), true)
    } else if let Some(name) = kitty_codepoint_name(codepoint) {
        (name.to_string(), false)
    } else if (1..=26).contains(&codepoint) {
        // Ctrl+letter comes as codepoint 1-26; 'a' is 97.
        (
            char::from_u32((codepoint + 96) as u32)
                .map(String::from)
                .unwrap_or_else(|| "?".to_string()),
            false,
        )
    } else {
        (safe_from_code_point(Some(codepoint)).to_lowercase(), true)
    };
    let text = if is_printable && text.is_none() {
        Some(safe_from_code_point(Some(codepoint)))
    } else {
        text
    };
    let mods = parse_kitty_modifiers(modifiers);
    Some(Keypress {
        name,
        ctrl: mods.ctrl,
        meta: mods.meta,
        shift: mods.shift,
        option: mods.option,
        super_: mods.super_,
        hyper: mods.hyper,
        caps_lock: mods.caps_lock,
        num_lock: mods.num_lock,
        event_type: Some(resolve_event_type(event_type)),
        sequence: s.to_string(),
        is_kitty_protocol: true,
        is_printable,
        text,
    })
}

fn parse_kitty_special_key(s: &str) -> Option<Keypress> {
    let caps = kitty_special_key_re().captures(s)?;
    let number: i64 = caps[1].parse().ok()?;
    let modifiers = (caps[2].parse::<i64>().ok()? - 1).max(0);
    let event_type: i64 = caps[3].parse().ok()?;
    let terminator = caps[4].chars().next()?;
    let name = if terminator == '~' {
        kitty_special_number_key(number)?
    } else {
        kitty_special_letter_key(terminator)?
    };
    let mods = parse_kitty_modifiers(modifiers);
    Some(Keypress {
        name: name.to_string(),
        ctrl: mods.ctrl,
        meta: mods.meta,
        shift: mods.shift,
        option: mods.option,
        super_: mods.super_,
        hyper: mods.hyper,
        caps_lock: mods.caps_lock,
        num_lock: mods.num_lock,
        event_type: Some(resolve_event_type(event_type)),
        sequence: s.to_string(),
        is_kitty_protocol: true,
        is_printable: false,
        text: None,
    })
}

/// The legacy `keyName` table.
fn key_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "OP" => "f1",
        "OQ" => "f2",
        "OR" => "f3",
        "OS" => "f4",
        "[11~" => "f1",
        "[12~" => "f2",
        "[13~" => "f3",
        "[14~" => "f4",
        "[[A" => "f1",
        "[[B" => "f2",
        "[[C" => "f3",
        "[[D" => "f4",
        "[[E" => "f5",
        "[15~" => "f5",
        "[17~" => "f6",
        "[18~" => "f7",
        "[19~" => "f8",
        "[20~" => "f9",
        "[21~" => "f10",
        "[23~" => "f11",
        "[24~" => "f12",
        "[A" => "up",
        "[B" => "down",
        "[C" => "right",
        "[D" => "left",
        "[E" => "clear",
        "[F" => "end",
        "[H" => "home",
        "OA" => "up",
        "OB" => "down",
        "OC" => "right",
        "OD" => "left",
        "OE" => "clear",
        "OF" => "end",
        "OH" => "home",
        "[1~" => "home",
        "[2~" => "insert",
        "[3~" => "delete",
        "[4~" => "end",
        "[5~" => "pageup",
        "[6~" => "pagedown",
        "[[5~" => "pageup",
        "[[6~" => "pagedown",
        "[7~" => "home",
        "[8~" => "end",
        "[a" => "up",
        "[b" => "down",
        "[c" => "right",
        "[d" => "left",
        "[e" => "clear",
        "[2$" => "insert",
        "[3$" => "delete",
        "[5$" => "pageup",
        "[6$" => "pagedown",
        "[7$" => "home",
        "[8$" => "end",
        "Oa" => "up",
        "Ob" => "down",
        "Oc" => "right",
        "Od" => "left",
        "Oe" => "clear",
        "[2^" => "insert",
        "[3^" => "delete",
        "[5^" => "pageup",
        "[6^" => "pagedown",
        "[7^" => "home",
        "[8^" => "end",
        "[Z" => "tab",
        _ => return None,
    })
}

fn is_shift_key_code(code: &str) -> bool {
    matches!(
        code,
        "[a" | "[b" | "[c" | "[d" | "[e" | "[2$" | "[3$" | "[5$" | "[6$" | "[7$" | "[8$" | "[Z"
    )
}

fn is_ctrl_key_code(code: &str) -> bool {
    matches!(
        code,
        "Oa" | "Ob" | "Oc" | "Od" | "Oe" | "[2^" | "[3^" | "[5^" | "[6^" | "[7^" | "[8^"
    )
}

/// The single character of `s`, when `s` holds exactly one.
fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if chars.next().is_none() {
        Some(first)
    } else {
        None
    }
}

/// `parseKeypress`: one input event decoded the way Ink decodes it.
///
/// The Buffer branch of the TS function has no Rust counterpart: the driver
/// reads its chunks as UTF-8 text.
pub fn parse_keypress(s: &str) -> Keypress {
    if let Some(keypress) = parse_kitty_keypress(s) {
        return keypress;
    }
    if let Some(keypress) = parse_kitty_special_key(s) {
        return keypress;
    }
    // The input matched the kitty CSI-u pattern but was rejected (an invalid
    // code point): a safe empty keypress, never a fall-through to the legacy
    // parser.
    if kitty_key_re().is_match(s) {
        return Keypress {
            sequence: s.to_string(),
            is_kitty_protocol: true,
            ..Keypress::default()
        };
    }

    let mut key = Keypress {
        sequence: s.to_string(),
        ..Keypress::default()
    };
    let chars = s.chars().count();
    let single = single_char(s);

    if s == "\r" || s == "\u{1b}\r" {
        // carriage return, or option+return on macOS
        key.name = "return".to_string();
        key.option = chars == 2;
    } else if s == "\n" {
        // enter, should have been called linefeed
        key.name = "enter".to_string();
    } else if s == "\t" {
        key.name = "tab".to_string();
    } else if s == "\u{8}" || s == "\u{1b}\u{8}" {
        // backspace or ctrl+h
        key.name = "backspace".to_string();
        key.meta = s.starts_with('\u{1b}');
    } else if s == "\u{7f}" || s == "\u{1b}\u{7f}" {
        // delete (enquirer's backspace, split off by Ink)
        key.name = "delete".to_string();
        key.meta = s.starts_with('\u{1b}');
    } else if s == "\u{1b}" || s == "\u{1b}\u{1b}" {
        // escape key
        key.name = "escape".to_string();
        key.meta = chars == 2;
    } else if s == " " || s == "\u{1b} " {
        key.name = "space".to_string();
        key.meta = chars == 2;
    } else if let Some(ch) = single.filter(|ch| *ch as u32 <= 0x1a) {
        // ctrl+letter: `String.fromCharCode(code + 'a'.charCodeAt(0) - 1)`
        key.name = char::from_u32(ch as u32 + 96)
            .map(String::from)
            .unwrap_or_default();
        key.ctrl = true;
    } else if single.is_some_and(|ch| ch.is_ascii_digit()) {
        key.name = "number".to_string();
    } else if let Some(ch) = single.filter(|ch| ch.is_ascii_lowercase()) {
        key.name = ch.to_string();
    } else if let Some(ch) = single.filter(|ch| ch.is_ascii_uppercase()) {
        key.name = ch.to_ascii_lowercase().to_string();
        key.shift = true;
    } else if let Some(caps) = meta_key_code_re().captures(s) {
        // meta+character key — the name stays empty, as in Ink.
        key.meta = true;
        key.shift = caps[1].chars().all(|ch| ch.is_ascii_uppercase());
    } else if let Some(caps) = fn_key_re().captures(s) {
        let leading: Vec<char> = s.chars().take(2).collect();
        key.option = leading.first() == Some(&'\u{1b}') && leading.get(1) == Some(&'\u{1b}');
        // Reassemble the key code leaving out the leading ESC's, the
        // modifier bitflag and any meaningless "1;" sequence.
        let code: String = [caps.get(1), caps.get(2), caps.get(4), caps.get(6)]
            .into_iter()
            .flatten()
            .map(|m| m.as_str())
            .collect();
        let modifier = caps
            .get(3)
            .or_else(|| caps.get(5))
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(1)
            - 1;
        key.ctrl = modifier & 4 != 0;
        // 10 is the enquirer legacy bitmask (alt 2 | super 8), kept as Ink
        // keeps it.
        key.meta = modifier & 10 != 0;
        key.shift = modifier & 1 != 0;
        key.name = key_name(&code).unwrap_or("").to_string();
        key.shift = is_shift_key_code(&code) || key.shift;
        key.ctrl = is_ctrl_key_code(&code) || key.ctrl;
    }

    key
}

// ---------------------------------------------------------------------------
// `useInput`'s `handleData`
// ---------------------------------------------------------------------------

/// `useInput`'s mapping: one input event becomes the `(input, key)` pair its
/// handler is called with, or `None` when Ink would swallow the key.
///
/// `exit_on_ctrl_c` is Ink's `exitOnCtrlC` option. The phantombot TUI renders
/// with `exitOnCtrlC: false` (`src/tui/index.tsx`), so ctrl+c reaches the
/// screens (chat's `^c` quits, the rest of the app ignores it).
pub fn decode_input(data: &str, exit_on_ctrl_c: bool) -> Option<DecodedInput> {
    let keypress = parse_keypress(data);
    let name = keypress.name.as_str();
    let mut key = InkKey {
        up_arrow: name == "up",
        down_arrow: name == "down",
        left_arrow: name == "left",
        right_arrow: name == "right",
        page_down: name == "pagedown",
        page_up: name == "pageup",
        home: name == "home",
        end: name == "end",
        return_: name == "return",
        escape: name == "escape",
        ctrl: keypress.ctrl,
        shift: keypress.shift,
        tab: name == "tab",
        backspace: name == "backspace",
        delete: name == "delete",
        // `parseKeypress` parses `\u001B\u001B[A` (meta + up arrow) as
        // `meta = false` with `option = true`, so Ink counts a bare escape,
        // an option-modified key and the escape name as meta.
        meta: keypress.meta || name == "escape" || keypress.option,
        super_: keypress.super_,
        hyper: keypress.hyper,
        caps_lock: keypress.caps_lock,
        num_lock: keypress.num_lock,
        event_type: keypress.event_type,
    };

    let mut input: String = if keypress.is_kitty_protocol {
        if keypress.is_printable {
            keypress.text.clone().unwrap_or_else(|| name.to_string())
        } else if keypress.ctrl && name.chars().count() == 1 {
            // Ctrl+letter via the codepoint 1-26 form is not printable text,
            // but the letter must still flow through to the handler.
            name.to_string()
        } else {
            String::new()
        }
    } else if keypress.ctrl {
        name.to_string()
    } else {
        keypress.sequence.clone()
    };

    if !keypress.is_kitty_protocol && NON_ALPHANUMERIC_KEYS.contains(&name) {
        input.clear();
    }
    // Strip the meta prefix a legacy sequence may have left behind.
    if input.starts_with('\u{1b}') {
        input = input[1..].to_string();
    }
    if single_char(&input).is_some_and(|ch| ch.is_ascii_uppercase()) {
        key.shift = true;
    }

    if exit_on_ctrl_c && input == "c" && key.ctrl {
        return None;
    }
    Some(DecodedInput { input, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(data: &str) -> DecodedInput {
        decode_input(data, false).expect("not swallowed")
    }

    // --- InputParser -----------------------------------------------------

    #[test]
    fn plain_text_stays_whole_as_one_event() {
        let mut parser = InputParser::new();
        assert_eq!(parser.push("hello world"), vec!["hello world".to_string()]);
        assert_eq!(parser.pending(), "");
        assert!(!parser.has_pending_escape());
    }

    #[test]
    fn an_escape_sequence_stands_alone() {
        let mut parser = InputParser::new();
        assert_eq!(
            parser.push("a\u{1b}[Ab"),
            vec!["a".to_string(), "\u{1b}[A".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn a_lone_escape_waits_for_the_next_chunk_or_a_flush() {
        let mut parser = InputParser::new();
        assert!(parser.push("\u{1b}").is_empty());
        assert_eq!(parser.pending(), "\u{1b}");
        assert!(parser.has_pending_escape());
        assert_eq!(parser.flush_pending_escape(), Some("\u{1b}".to_string()));
        assert!(!parser.has_pending_escape());
        assert_eq!(parser.flush_pending_escape(), None);
    }

    #[test]
    fn a_split_sequence_joins_across_chunks() {
        let mut parser = InputParser::new();
        assert!(parser.push("\u{1b}[").is_empty());
        assert_eq!(parser.push("A"), vec!["\u{1b}[A".to_string()]);
        assert_eq!(parser.pending(), "");
    }

    #[test]
    fn an_incomplete_csi_sequence_stays_pending() {
        let mut parser = InputParser::new();
        assert!(parser.push("\u{1b}[1;").is_empty());
        assert!(parser.has_pending_escape());
        assert_eq!(parser.push("2A"), vec!["\u{1b}[1;2A".to_string()]);
    }

    #[test]
    fn an_ss3_sequence_needs_its_final_byte() {
        let mut parser = InputParser::new();
        assert!(parser.push("\u{1b}O").is_empty());
        assert_eq!(parser.push("A"), vec!["\u{1b}OA".to_string()]);
    }

    #[test]
    fn a_double_escape_waits_and_then_parses_as_one_control_sequence() {
        let mut parser = InputParser::new();
        assert!(parser.push("\u{1b}\u{1b}").is_empty());
        assert_eq!(parser.push("[A"), vec!["\u{1b}\u{1b}[A".to_string()]);
    }

    #[test]
    fn a_double_escape_before_plain_text_is_two_escapes() {
        let mut parser = InputParser::new();
        assert_eq!(
            parser.push("\u{1b}\u{1b}x"),
            vec!["\u{1b}\u{1b}".to_string(), "x".to_string()]
        );
    }

    #[test]
    fn meta_plus_a_letter_is_one_escaped_code_point() {
        let mut parser = InputParser::new();
        assert_eq!(parser.push("\u{1b}A"), vec!["\u{1b}A".to_string()]);
        assert_eq!(parser.push("\u{1b}é"), vec!["\u{1b}é".to_string()]);
    }

    #[test]
    fn a_broken_sequence_emits_what_it_can_and_keeps_the_rest() {
        let mut parser = InputParser::new();
        assert_eq!(parser.push("\u{1b}[\u{1b}"), vec!["\u{1b}[".to_string()]);
        assert_eq!(parser.pending(), "\u{1b}");
    }

    #[test]
    fn reset_drops_pending_bytes() {
        let mut parser = InputParser::new();
        parser.push("\u{1b}[");
        parser.reset();
        assert_eq!(parser.pending(), "");
        assert!(!parser.has_pending_escape());
    }

    // --- parseKeypress: legacy -------------------------------------------

    #[test]
    fn a_plain_letter_is_its_own_name() {
        let key = parse_keypress("a");
        assert_eq!(key.name, "a");
        assert!(!key.ctrl && !key.meta && !key.shift && !key.option);
        assert_eq!(key.sequence, "a");
    }

    #[test]
    fn uppercase_sets_shift() {
        let key = parse_keypress("A");
        assert_eq!(key.name, "a");
        assert!(key.shift);
    }

    #[test]
    fn ctrl_letters_come_from_the_control_codes() {
        let key = parse_keypress("\u{3}");
        assert_eq!(key.name, "c");
        assert!(key.ctrl);
        let q = parse_keypress("\u{11}");
        assert_eq!(q.name, "q");
        assert!(q.ctrl);
    }

    #[test]
    fn return_and_option_return() {
        let ret = parse_keypress("\r");
        assert_eq!(ret.name, "return");
        assert!(!ret.option);
        let alt = parse_keypress("\u{1b}\r");
        assert_eq!(alt.name, "return");
        assert!(alt.option);
    }

    #[test]
    fn linefeed_is_enter_and_tab_is_tab() {
        assert_eq!(parse_keypress("\n").name, "enter");
        assert_eq!(parse_keypress("\t").name, "tab");
    }

    #[test]
    fn backspace_is_ctrl_h_and_delete_is_del() {
        assert_eq!(parse_keypress("\u{8}").name, "backspace");
        assert_eq!(parse_keypress("\u{7f}").name, "delete");
        let meta_backspace = parse_keypress("\u{1b}\u{8}");
        assert_eq!(meta_backspace.name, "backspace");
        assert!(meta_backspace.meta);
    }

    #[test]
    fn a_bare_escape_is_the_escape_key_and_double_escape_is_meta_escape() {
        let esc = parse_keypress("\u{1b}");
        assert_eq!(esc.name, "escape");
        assert!(!esc.meta);
        let meta = parse_keypress("\u{1b}\u{1b}");
        assert_eq!(meta.name, "escape");
        assert!(meta.meta);
    }

    #[test]
    fn space_is_space() {
        let key = parse_keypress(" ");
        assert_eq!(key.name, "space");
        assert!(!key.meta);
        let meta = parse_keypress("\u{1b} ");
        assert_eq!(meta.name, "space");
        assert!(meta.meta);
    }

    #[test]
    fn csi_arrows_and_function_keys() {
        assert_eq!(parse_keypress("\u{1b}[A").name, "up");
        assert_eq!(parse_keypress("\u{1b}[B").name, "down");
        assert_eq!(parse_keypress("\u{1b}[C").name, "right");
        assert_eq!(parse_keypress("\u{1b}[D").name, "left");
        assert_eq!(parse_keypress("\u{1b}[H").name, "home");
        assert_eq!(parse_keypress("\u{1b}[F").name, "end");
        assert_eq!(parse_keypress("\u{1b}[3~").name, "delete");
        assert_eq!(parse_keypress("\u{1b}[5~").name, "pageup");
        assert_eq!(parse_keypress("\u{1b}[6~").name, "pagedown");
        assert_eq!(parse_keypress("\u{1b}[[A").name, "f1");
        assert_eq!(parse_keypress("\u{1b}OP").name, "f1");
        assert_eq!(parse_keypress("\u{1b}[24~").name, "f12");
    }

    #[test]
    fn modified_arrows_take_their_modifier_bits() {
        let shift_up = parse_keypress("\u{1b}[1;2A");
        assert_eq!(shift_up.name, "up");
        assert!(shift_up.shift && !shift_up.ctrl && !shift_up.meta);
    }

    #[test]
    fn an_unknown_fn_key_code_has_no_name() {
        let key = parse_keypress("\u{1b}[99~");
        assert_eq!(key.name, "");
    }

    #[test]
    fn shift_tab_reassembles_as_tab_plus_shift() {
        let key = parse_keypress("\u{1b}[1;2Z");
        assert_eq!(key.name, "tab");
        assert!(key.shift);
    }

    #[test]
    fn meta_plus_letter_sets_meta_and_carries_no_name() {
        let key = parse_keypress("\u{1b}A");
        assert_eq!(key.name, "");
        assert!(key.meta);
        assert!(key.shift, "the meta key regex records the uppercase letter");
    }

    // --- parseKeypress: kitty -------------------------------------------------

    #[test]
    fn kitty_printable_key_carries_its_text() {
        let key = parse_keypress("\u{1b}[97u");
        assert!(key.is_kitty_protocol);
        assert!(key.is_printable);
        assert_eq!(key.name, "a");
        assert_eq!(key.text.as_deref(), Some("a"));
        assert_eq!(key.event_type, Some(EventType::Press));
    }

    #[test]
    fn kitty_modifiers_use_the_protocol_bits() {
        // modifiers are encoded as (value - 1): 5 → 4 = ctrl
        let ctrl_a = parse_keypress("\u{1b}[97;5u");
        assert!(ctrl_a.ctrl && !ctrl_a.shift && !ctrl_a.meta);
        // 3 → 2 = alt (option)
        let alt_a = parse_keypress("\u{1b}[97;3u");
        assert!(alt_a.option && !alt_a.ctrl);
        // 9 → 8 = super
        let super_a = parse_keypress("\u{1b}[97;9u");
        assert!(super_a.super_);
        // 65 → 64 = caps lock, 129 → 128 = num lock; 193 covers both.
        let locks = parse_keypress("\u{1b}[97;193u");
        assert!(locks.caps_lock && locks.num_lock);
    }

    #[test]
    fn kitty_ctrl_codepoints_one_to_twenty_six_name_the_letter() {
        let key = parse_keypress("\u{1b}[3;5u");
        assert_eq!(key.name, "c");
        assert!(key.ctrl);
        assert!(!key.is_printable);
    }

    #[test]
    fn kitty_special_keys_and_event_types() {
        let up = parse_keypress("\u{1b}[1;1:1A");
        assert_eq!(up.name, "up");
        assert!(up.is_kitty_protocol);
        assert!(!up.is_printable);
        assert_eq!(up.event_type, Some(EventType::Press));

        let release = parse_keypress("\u{1b}[3;1:3~");
        assert_eq!(release.name, "delete");
        assert_eq!(release.event_type, Some(EventType::Release));

        let repeat = parse_keypress("\u{1b}[1;1:2A");
        assert_eq!(repeat.event_type, Some(EventType::Repeat));
    }

    #[test]
    fn kitty_space_and_return_are_printable() {
        let space = parse_keypress("\u{1b}[32u");
        assert_eq!(space.name, "space");
        assert!(space.is_printable);
        assert_eq!(space.text.as_deref(), Some(" "));

        let ret = parse_keypress("\u{1b}[13u");
        assert_eq!(ret.name, "return");
        assert!(ret.is_printable);
        assert_eq!(ret.text.as_deref(), Some("\r"));
    }

    #[test]
    fn kitty_text_field_overrides_the_codepoint() {
        let key = parse_keypress("\u{1b}[97;1;65:66u");
        assert_eq!(key.text.as_deref(), Some("AB"));
    }

    #[test]
    fn a_kitty_sequence_with_an_invalid_codepoint_is_a_safe_empty_keypress() {
        let key = parse_keypress("\u{1b}[99999999u");
        assert!(key.is_kitty_protocol);
        assert!(!key.is_printable);
        assert_eq!(key.name, "");
        assert!(!key.ctrl && !key.meta && !key.shift);
    }

    // --- decode_input (useInput) ---------------------------------------------

    #[test]
    fn a_plain_letter_passes_its_character() {
        let d = decoded("a");
        assert_eq!(d.input, "a");
        assert_eq!(d.key, InkKey::default());
    }

    #[test]
    fn uppercase_marks_shift_on_the_key() {
        let d = decoded("A");
        assert_eq!(d.input, "A");
        assert!(d.key.shift);
    }

    #[test]
    fn return_passes_the_carriage_return() {
        let d = decoded("\r");
        assert_eq!(d.input, "\r");
        assert!(d.key.return_);
    }

    #[test]
    fn option_return_still_reads_as_return_and_meta() {
        let d = decoded("\u{1b}\r");
        assert_eq!(d.input, "\r");
        assert!(d.key.return_);
        assert!(d.key.meta);
    }

    #[test]
    fn named_keys_pass_an_empty_input() {
        let up = decoded("\u{1b}[A");
        assert_eq!(up.input, "");
        assert!(up.key.up_arrow);

        let tab = decoded("\t");
        assert_eq!(tab.input, "");
        assert!(tab.key.tab);

        let del = decoded("\u{7f}");
        assert_eq!(del.input, "");
        assert!(del.key.delete);

        let bksp = decoded("\u{8}");
        assert_eq!(bksp.input, "");
        assert!(bksp.key.backspace);

        let page_up = decoded("\u{1b}[5~");
        assert_eq!(page_up.input, "");
        assert!(page_up.key.page_up);
    }

    #[test]
    fn space_passes_its_character() {
        let d = decoded(" ");
        assert_eq!(d.input, " ");
        assert!(!d.key.return_ && !d.key.escape);
    }

    #[test]
    fn ctrl_c_passes_its_letter_unless_ink_exits_on_it() {
        let d = decoded("\u{3}");
        assert_eq!(d.input, "c");
        assert!(d.key.ctrl);
        assert_eq!(decode_input("\u{3}", true), None);
        // Other ctrl keys are never swallowed.
        assert!(decode_input("\u{11}", true).is_some());
    }

    #[test]
    fn a_bare_escape_is_escape_and_meta_with_no_input() {
        let d = decoded("\u{1b}");
        assert_eq!(d.input, "");
        assert!(d.key.escape);
        assert!(d.key.meta);
    }

    #[test]
    fn meta_plus_arrow_keeps_its_arrow_and_meta() {
        let d = decoded("\u{1b}\u{1b}[A");
        assert_eq!(d.input, "");
        assert!(d.key.up_arrow);
        assert!(d.key.meta);
        assert!(!d.key.shift);
    }

    #[test]
    fn meta_plus_letter_strips_the_escape_prefix() {
        let d = decoded("\u{1b}a");
        assert_eq!(d.input, "a");
        assert!(d.key.meta);
        let d = decoded("\u{1b}A");
        assert_eq!(d.input, "A");
        assert!(d.key.meta);
        assert!(d.key.shift);
    }

    #[test]
    fn shift_arrow_sets_shift() {
        let d = decoded("\u{1b}[1;2A");
        assert_eq!(d.input, "");
        assert!(d.key.up_arrow);
        assert!(d.key.shift);
    }

    #[test]
    fn a_paste_is_one_handler_call_with_the_whole_text() {
        let d = decoded("hello world");
        assert_eq!(d.input, "hello world");
        assert_eq!(d.key, InkKey::default());
    }

    #[test]
    fn kitty_ctrl_letter_passes_the_letter() {
        let d = decoded("\u{1b}[97;5u");
        assert_eq!(d.input, "a");
        assert!(d.key.ctrl);
    }

    #[test]
    fn kitty_non_printable_passes_no_input() {
        let d = decoded("\u{1b}[1;1:1A");
        assert_eq!(d.input, "");
        assert!(d.key.up_arrow);
        assert_eq!(d.key.event_type, Some(EventType::Press));
    }

    #[test]
    fn kitty_super_reaches_the_key() {
        let d = decoded("\u{1b}[97;9u");
        assert_eq!(d.input, "a");
        assert!(d.key.super_);
    }

    #[test]
    fn kitty_codepoint_ctrl_letter_passes_its_letter_name() {
        let d = decoded("\u{1b}[3;5u");
        assert_eq!(d.input, "c");
        assert!(d.key.ctrl);
    }

    #[test]
    fn the_parser_and_the_decoder_compose_into_use_input_calls() {
        let mut parser = InputParser::new();
        let mut events = parser.push("\u{1b}[A");
        events.extend(parser.push("\r"));
        events.extend(parser.push("q"));
        let calls: Vec<(String, InkKey)> = events
            .iter()
            .map(|event| decode_input(event, false).expect("not swallowed"))
            .map(|d| (d.input, d.key))
            .collect();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].1.up_arrow);
        assert_eq!(calls[1].0, "\r");
        assert!(calls[1].1.return_);
        assert_eq!(calls[2].0, "q");
    }
}
