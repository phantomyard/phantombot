//! Rendering ATTACKER-INFLUENCED strings into a system prompt
//! (`src/lib/promptSafeText.ts`, single-line half).
//!
//! Makes a string INERT AS MARKUP: one line, no control characters, no
//! backticks to close a span a template opened, bounded length. It does NOT
//! make the content trustworthy — the surrounding prose naming the block as
//! data is the other half. The block half (`inert_block`) already lives in
//! `memory::journal`.

use crate::js;

/// Longest a single interpolated field may be before it is elided.
pub const DEFAULT_MAX_CHARS: usize = 200;

/// Codepoint ranges that let a string break out of the line or span it is in:
/// C0/C1 controls and DEL, U+2028/2029, zero-width/bidi marks, bidi overrides
/// and isolates.
fn unsafe_char(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// JS `\s`: whitespace plus line terminators.
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// UTF-16 code-unit length (JS `.length`).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `inertText`: one line, no markup escapes, bounded. Backticks become
/// apostrophes so a value wrapped in a code span cannot close it.
pub fn inert_text(value: Option<&str>, max_chars: usize) -> String {
    let value = match value {
        Some(v) if !v.is_empty() => v,
        _ => return String::new(),
    };
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        out.push(if unsafe_char(c) { ' ' } else { c });
    }
    let out = out.replace('`', "'");
    let mut collapsed = String::with_capacity(out.len());
    let mut in_space = false;
    for c in out.chars() {
        if js_space(c) {
            if !in_space {
                collapsed.push(' ');
            }
            in_space = true;
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }
    let flattened = js::trim(&collapsed);
    if js_len(flattened) <= max_chars {
        return flattened.to_string();
    }
    format!("{}...", take_utf16(flattened, max_chars))
}

/// `inertText`, with a visible placeholder when the result is empty.
pub fn inert_field(value: Option<&str>, placeholder: &str, max_chars: usize) -> String {
    let text = inert_text(value, max_chars);
    if text.is_empty() {
        placeholder.to_string()
    } else {
        text
    }
}

/// First `max` UTF-16 code units of `s` (JS `.slice(0, max)`), never splitting
/// a surrogate pair into an unpaired unit.
fn take_utf16(s: &str, max: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > max {
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_newlines_and_strips_controls_and_bidi() {
        assert_eq!(
            inert_text(Some("a\nb\u{2028}c\u{200b}d\u{202e}e"), 200),
            "a b c d e"
        );
        assert_eq!(inert_text(Some("  spaced \t out  "), 200), "spaced out");
    }

    #[test]
    fn backticks_become_apostrophes() {
        assert_eq!(inert_text(Some("`tick`"), 200), "'tick'");
    }

    #[test]
    fn bounds_with_ellipsis_in_utf16_units() {
        assert_eq!(inert_text(Some("abcdef"), 3), "abc...");
        assert_eq!(inert_text(Some("😀😀😀"), 3), "😀...");
        assert_eq!(inert_text(Some(""), 200), "");
        assert_eq!(inert_text(None, 200), "");
    }

    #[test]
    fn inert_field_uses_placeholder_when_empty() {
        assert_eq!(inert_field(Some("\n\t"), "(none)", 200), "(none)");
        assert_eq!(inert_field(Some("x"), "(none)", 200), "x");
    }
}
