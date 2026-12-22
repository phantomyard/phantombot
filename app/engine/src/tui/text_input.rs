//! One keystroke chunk, applied to a text field (`src/tui/textInput.ts`).
//!
//! Ink reports `key.return` only for a chunk that is EXACTLY `"\r"`. A chunk
//! can carry a newline inside it — a paste, or a terminal that batched
//! keystrokes under load — and then the newline is not a submit, it is a
//! character. Handled naively, `"alice\r"` becomes a persona literally named
//! `"alice\n"`: a directory with a newline in its name, created without a word
//! of warning.
//!
//! So the rule lives here once: split on newlines, the text before the FIRST
//! newline completes the current value and submits, whatever follows stays in
//! the box.

use crate::js;

/// What the field should hold afterwards, and the value to submit when the
/// chunk contained a newline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextChunkResult {
    /// What the field should hold afterwards.
    pub text: String,
    /// Present when the chunk contained a newline: the value to submit.
    pub submit: Option<String>,
}

/// Split on `/\r\n|\r|\n/`, the same three flavours the TS regex matches.
fn split_newlines(chunk: &str) -> Vec<&str> {
    let bytes = chunk.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                parts.push(&chunk[start..i]);
                i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'\n' => {
                parts.push(&chunk[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    parts.push(&chunk[start..]);
    parts
}

/// `applyTextChunk(current, chunk)`.
pub fn apply_text_chunk(current: &str, chunk: &str) -> TextChunkResult {
    let parts = split_newlines(chunk);
    if parts.len() == 1 {
        return TextChunkResult {
            text: format!("{current}{chunk}"),
            submit: None,
        };
    }
    let head = parts[0];
    let rest = js::trim(&parts[1..].join(" ")).to_string();
    let submit = js::trim(&format!("{current}{head}")).to_string();
    if submit.is_empty() {
        TextChunkResult {
            text: rest,
            submit: None,
        }
    } else {
        TextChunkResult {
            text: rest,
            submit: Some(submit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(text: &str, submit: Option<&str>) -> TextChunkResult {
        TextChunkResult {
            text: text.to_string(),
            submit: submit.map(str::to_string),
        }
    }

    #[test]
    fn plain_typing_just_appends() {
        assert_eq!(apply_text_chunk("ali", "c"), result("alic", None));
    }

    #[test]
    fn a_batched_newline_submits_what_came_before_it() {
        assert_eq!(apply_text_chunk("ali", "ce\r"), result("", Some("alice")));
    }

    #[test]
    fn a_bare_newline_submits_the_field_as_it_stands() {
        assert_eq!(apply_text_chunk("alice", "\r"), result("", Some("alice")));
    }

    #[test]
    fn text_after_the_newline_stays_in_the_box() {
        assert_eq!(
            apply_text_chunk("", "alice\nand then some"),
            result("and then some", Some("alice"))
        );
    }

    #[test]
    fn every_newline_flavour_counts() {
        for nl in ["\r", "\n", "\r\n"] {
            assert_eq!(
                apply_text_chunk("a", &format!("b{nl}")),
                result("", Some("ab")),
                "newline {nl:?}"
            );
        }
    }

    #[test]
    fn an_empty_field_with_a_newline_submits_nothing() {
        assert_eq!(apply_text_chunk("  ", "\r"), result("", None));
    }

    #[test]
    fn a_pasted_multi_line_block_keeps_the_rest_joined_by_one_space() {
        // `parts.slice(1).join(" ")` — every further line joins with a single
        // space, then JS trim() (not Rust's: U+0085 is not whitespace there).
        assert_eq!(
            apply_text_chunk("", "alice\nand then\nsome"),
            result("and then some", Some("alice"))
        );
        assert_eq!(apply_text_chunk("x", "a\r\n\nb"), result("b", Some("xa")));
    }

    #[test]
    fn only_a_carriage_return_before_a_newline_pairs() {
        // "a\r\r\nb": the first \r is its own separator, then \r\n pairs.
        assert_eq!(apply_text_chunk("", "a\r\r\nb"), result("b", Some("a")));
    }
}
