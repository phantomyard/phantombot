//! The Ink/Yoga layout arithmetic the screens need, without a layout engine.
//!
//! Ink lays a row out with Yoga. Reproducing its frames means reproducing the
//! two rules the screens actually hit, and the goldens in `app/tui-frames/`
//! pin the numbers:
//!
//! * **Percentage widths** resolve against the container's inner width, and
//!   the children **shrink proportionally** (`Box` defaults to
//!   `flexShrink: 1`) when their bases overflow that width.
//! * Yoga keeps those edges as floats and rounds only **absolute positions**
//!   at the end (half up), so a child's printed left edge is
//!   `round(cumulative width)`, never the sum of rounded widths.
//!
//! Screens that stretch to fit (`alignSelf: flex-start`, e.g. a list row) do
//! not shrink; their children take their full percentage bases.

use super::canvas::Canvas;

/// One child placed in a row: its left edge and its clipped text width, in
/// columns relative to the row's origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub x: usize,
    pub width: usize,
}

fn round_half_up(v: f64) -> usize {
    if v <= 0.0 {
        0
    } else {
        (v + 0.5).floor() as usize
    }
}

/// Lay out a row of children whose bases are already resolved (in columns)
/// inside `inner` columns. `shrink` mirrors `flexShrink: 1` on a constrained
/// container; pass `false` for a stretch-to-fit row like a `Selectable` list
/// item.
pub fn resolve_row(inner: f64, bases: &[f64], shrink: bool) -> Vec<Slot> {
    let mut widths = bases.to_vec();
    if shrink {
        let total: f64 = widths.iter().sum();
        if total > inner && total > 0.0 {
            let k = inner / total;
            for w in &mut widths {
                *w *= k;
            }
        }
    }
    let mut out = Vec::with_capacity(widths.len());
    let mut cum = 0.0f64;
    for w in widths {
        let left = round_half_up(cum);
        cum += w;
        let right = round_half_up(cum);
        out.push(Slot {
            x: left,
            width: right.saturating_sub(left),
        });
    }
    out
}

/// A row of percentage-width children plus a fixed lead-in (columns), under
/// `flexShrink: 1`.
pub fn pct_row(inner: f64, lead_in: f64, pcts: &[f64]) -> Vec<Slot> {
    let mut bases = Vec::with_capacity(pcts.len() + 1);
    bases.push(lead_in);
    for p in pcts {
        bases.push(inner * p);
    }
    resolve_row(inner, &bases, true)
}

/// A stretch-to-fit row: percentage widths against `basis` columns, no shrink.
pub fn fit_pct_row(basis: f64, pcts: &[f64]) -> Vec<Slot> {
    let bases: Vec<f64> = pcts.iter().map(|p| basis * p).collect();
    resolve_row(basis, &bases, false)
}

fn char_width(_c: char) -> usize {
    // The TUI's own glyphs and text are single-width; the frames are the
    // contract and are measured in columns.
    1
}

/// Clip `text` to at most `width` columns (Ink's `wrap="truncate"`).
pub fn truncate(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = char_width(c);
        if used + w > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// Clip `text` to `width` columns with a trailing ellipsis when it does not
/// fit (`cli-truncate`, what Ink's `wrap="truncate"` applies past the width).
pub fn truncate_ellipsis(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('…');
    out
}

/// Greedy word wrap the way Ink's `wrap-ansi` breaks a `<Text>` node.
///
/// Ink fills a line up to `width` columns and breaks at the last space that
/// still reaches it; the space itself stays on the line when it fits and is
/// carried to the front of the continuation line when the line is already
/// full. That one column is visible in the wizard frames
/// (`app/tui-frames/wizard-name.txt` row 4 starts with two spaces), so the
/// wrap has to reproduce it exactly.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut rest = text;
    loop {
        if rest.chars().count() <= width {
            lines.push(rest.to_string());
            break;
        }
        // Column index of each character, to find the last space at or before
        // `width` (a space AT `width` is the one that gets carried over).
        let mut space_at: Option<usize> = None;
        for (i, c) in rest.chars().enumerate() {
            if i > width {
                break;
            }
            if c == ' ' {
                space_at = Some(i);
            }
        }
        match space_at {
            Some(p) if p == width => {
                lines.push(rest.chars().take(p).collect::<String>());
                rest = &rest[char_byte_index(rest, p)..];
            }
            Some(p) => {
                lines.push(rest.chars().take(p).collect::<String>());
                rest = &rest[char_byte_index(rest, p + 1)..];
            }
            // No space fits: hard break at the width.
            None => {
                lines.push(rest.chars().take(width).collect::<String>());
                rest = &rest[char_byte_index(rest, width)..];
            }
        }
    }
    lines
}

/// Byte offset of character index `n` in `s` (or the end of the string).
fn char_byte_index(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len())
}

/// Column width of a glyph the way wrap-ansi measures text (`string-width`
/// 7.2.0): the symbol glyphs that render double-width in a terminal take two
/// cells (`⚠ ⚙ ↕ ▶ ✖ ✉`), everything else the TUI prints takes one.
pub fn symbol_width(c: char) -> usize {
    match c {
        '⚠' | '⚙' | '↕' | '▶' | '✖' | '✉' => 2,
        _ => 1,
    }
}

/// Visible column width of `text` under [`symbol_width`].
fn column_width(text: &str) -> usize {
    text.chars().map(symbol_width).sum()
}

/// Break a word that does not fit on a row, character by character
/// (`wrapWord` in wrap-ansi).
fn wrap_long_word(rows: &mut Vec<String>, word: &str, columns: usize) {
    let chars: Vec<char> = word.chars().collect();
    let mut visible = rows.last().map(|r| column_width(r)).unwrap_or(0);
    for (index, &character) in chars.iter().enumerate() {
        let width = symbol_width(character);
        if visible + width <= columns {
            if let Some(last) = rows.last_mut() {
                last.push(character);
            }
        } else {
            rows.push(character.to_string());
            visible = 0;
        }
        visible += width;
        if visible == columns && index < chars.len() - 1 {
            rows.push(String::new());
            visible = 0;
        }
    }
}

/// wrap-ansi in Ink's `<Text>` configuration: `trim: false, hard: true`.
///
/// Words are split on single spaces and rejoined greedily; because trimming is
/// off, a row that already fills the width (`rowWidth >= columns`) starts the
/// next row with a space, and a row that overflows carries the break space as
/// a trailing space instead. Plain text only (no ANSI escapes).
fn wrap_ansi_hard(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut rows: Vec<String> = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        let mut row_width = rows.last().map(|r| column_width(r)).unwrap_or(0);
        if index != 0 {
            if row_width >= columns {
                rows.push(String::new());
                row_width = 0;
            }
            if let Some(last) = rows.last_mut() {
                last.push(' ');
            }
            row_width += 1;
        }
        let word_width = column_width(word);
        if word_width > columns {
            wrap_long_word(&mut rows, word, columns);
            continue;
        }
        if row_width + word_width > columns && row_width > 0 && word_width > 0 {
            rows.push(String::new());
        }
        if let Some(last) = rows.last_mut() {
            last.push_str(word);
        }
    }
    rows
}

/// Wrap `text` the way Ink renders a wrapped `<Text>` node.
///
/// Ink wraps twice: the Yoga measure pass wraps at the container width and
/// reports the widest line measured with string-width 8 (where every symbol
/// in [`symbol_width`] is ONE column), then the render pass re-wraps the
/// original text at that measured width. For ASCII text the two widths agree;
/// for a line whose widest line carries `⚠` the render pass wraps one column
/// earlier and the continuation line starts with a space (the recorded Ink
/// screen of the Vault warning line).
pub fn wrap_ink_text(text: &str, width: usize) -> Vec<String> {
    let first = wrap_ansi_hard(text, width);
    let measured = first
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
        .max(1);
    wrap_ansi_hard(text, measured)
}

/// Draw `text` clipped to the box `[x, x + width)` on `canvas` row `y`,
/// offset by the frame's body origin (`left` = 1 for the bare frame).
pub fn put_cell(canvas: &mut Canvas, left: usize, y: usize, slot: Slot, text: &str) {
    canvas.put(left + slot.x, y, &truncate(text, slot.width));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_header_columns_shrink_to_fit_the_body() {
        // The column header row at 100 cols: 4 lead-in + 16/12/16/24/10/12/10 %
        // of the 98-col body, shrunk proportionally (total 102 > 98).
        let slots = pct_row(98.0, 4.0, &[0.16, 0.12, 0.16, 0.24, 0.10, 0.12, 0.10]);
        let xs: Vec<usize> = slots.iter().map(|s| s.x).collect();
        assert_eq!(xs, vec![0, 4, 19, 30, 45, 68, 77, 89]);
    }

    #[test]
    fn selectable_row_does_not_shrink_and_rounds_cumulative_edges() {
        // `Selectable` is `alignSelf: flex-start` and pads right 1, so its
        // percentage children resolve against 97 and keep their full bases.
        let slots = fit_pct_row(97.0, &[0.16, 0.12, 0.16, 0.24, 0.10, 0.12, 0.10]);
        let xs: Vec<usize> = slots.iter().map(|s| 4 + s.x).collect();
        assert_eq!(xs, vec![4, 20, 31, 47, 70, 80, 91]);
    }

    #[test]
    fn host_row_columns_match_the_frame() {
        let slots = pct_row(98.0, 0.0, &[0.24, 0.26, 0.16, 0.34]);
        let xs: Vec<usize> = slots.iter().map(|s| s.x).collect();
        assert_eq!(xs, vec![0, 0, 24, 49, 65]);
    }

    #[test]
    fn truncate_clips_to_width() {
        assert_eq!(truncate("claude", 4), "clau");
        assert_eq!(truncate("ok", 4), "ok");
        assert_eq!(truncate("claude", 0), "");
    }

    #[test]
    fn truncate_ellipsis_marks_the_cut() {
        assert_eq!(truncate_ellipsis("update", 6), "update");
        assert_eq!(truncate_ellipsis("update", 5), "upda…");
        assert_eq!(truncate_ellipsis("update", 1), "…");
        assert_eq!(truncate_ellipsis("update", 0), "");
    }

    #[test]
    fn wrap_ink_text_matches_the_recorded_warning_line() {
        // The Vault screen's warning line: the widest first-pass line holds
        // ⚠ (2 columns in wrap-ansi, 1 in the measure pass), so Ink's render
        // pass wraps at 97 and the continuation carries a leading space.
        let text = "⚠  ELEVENLABS_API_KEY, GEMINI_API_KEY, TELEGRAM_BOT_TOKEN — configured but not set. That feature will be skipped.";
        assert_eq!(
            wrap_ink_text(text, 98),
            vec![
                "⚠  ELEVENLABS_API_KEY, GEMINI_API_KEY, TELEGRAM_BOT_TOKEN — configured but not set. That feature",
                " will be skipped.",
            ]
        );
        // A longer list widens the first-pass line to 90 measured columns.
        let long = "⚠  MY_VOICE_KEY, OPENAI_API_KEY, PHANTOMBOT_PI_API_KEY, PHANTOMBOT_PI_API_KEY_PI_PRIMARY, TELEGRAM_BOT_TOKEN — configured but not set. That feature will be skipped.";
        assert_eq!(
            wrap_ink_text(long, 98),
            vec![
                "⚠  MY_VOICE_KEY, OPENAI_API_KEY, PHANTOMBOT_PI_API_KEY, PHANTOMBOT_PI_API_KEY_PI_PRIMARY,",
                " TELEGRAM_BOT_TOKEN — configured but not set. That feature will be skipped.",
            ]
        );
        // Plain ASCII text is unaffected: one pass, no carried space.
        assert_eq!(wrap_ink_text("one two three", 8), vec!["one two ", "three"]);
        assert_eq!(
            wrap_ink_text("Old vectors are kept until this finishes; recall stays on lexical in the meantime.", 98),
            vec!["Old vectors are kept until this finishes; recall stays on lexical in the meantime."]
        );
    }

    #[test]
    fn wrap_text_carries_the_space_only_when_the_line_is_full() {
        // "two" ends at column 7: a 7-col line is full, so the break space
        // is carried onto the continuation line.
        assert_eq!(wrap_text("one two three", 7), vec!["one two", " three"]);
        // One more column and the space is consumed by the end of the line.
        assert_eq!(wrap_text("one two three", 8), vec!["one two", "three"]);
        // A line that fits entirely is left alone.
        assert_eq!(wrap_text("one two", 7), vec!["one two"]);
        // No space inside the width: hard break.
        assert_eq!(wrap_text("abcdefgh", 3), vec!["abc", "def", "gh"]);
    }
}
