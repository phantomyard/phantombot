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
use super::markdown;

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

/// Clip `text` to at most `width` columns (Ink's `wrap="truncate"`): measured
/// in terminal columns and cut between grapheme clusters.
pub fn truncate(text: &str, width: usize) -> String {
    markdown::slice_to_width(text, width)
}

/// Clip `text` to `width` columns with a trailing ellipsis when it does not
/// fit (`cli-truncate`, what Ink's `wrap="truncate"` applies past the width).
/// Measured in terminal columns and cut between grapheme clusters.
pub fn truncate_ellipsis(text: &str, width: usize) -> String {
    if markdown::text_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    format!("{}…", markdown::slice_to_width(text, width - 1))
}

/// Greedy word wrap the way Ink's `wrap-ansi` breaks a `<Text>` node.
///
/// Ink fills a line up to `width` columns and breaks at the last space that
/// still reaches it; the space itself stays on the line when it fits and is
/// carried to the front of the continuation line when the line is already
/// full. That one column is visible in the wizard frames
/// (`app/tui-frames/wizard-name.txt` row 4 starts with two spaces), so the
/// wrap has to reproduce it exactly. Widths are terminal columns and cuts
/// fall between grapheme clusters.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    // A newline always starts a new row, as in Ink.
    if text.contains('\n') {
        return text
            .split('\n')
            .flat_map(|line| wrap_text(line, width))
            .collect();
    }
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut rest = text;
    loop {
        if markdown::text_width(rest) <= width {
            lines.push(rest.to_string());
            break;
        }
        let gs = markdown::graphemes(rest);
        // Column at which each grapheme starts.
        let mut starts = Vec::with_capacity(gs.len());
        let mut used = 0usize;
        for g in &gs {
            starts.push(used);
            used += markdown::text_width(g);
        }
        // Last space starting at or before `width` columns.
        let mut space: Option<usize> = None;
        for (i, g) in gs.iter().enumerate() {
            if starts[i] > width {
                break;
            }
            if *g == " " {
                space = Some(i);
            }
        }
        match space {
            // The space lands at the column limit: the line is full and the
            // space is carried to the front of the continuation line.
            Some(p) if starts[p] == width => {
                lines.push(gs[..p].concat());
                rest = &rest[byte_at(rest, p)..];
            }
            Some(p) => {
                lines.push(gs[..p].concat());
                rest = &rest[byte_at(rest, p + 1)..];
            }
            // No space fits: hard break at the width, between graphemes.
            None => {
                let mut cut = 0usize;
                let mut cols = 0usize;
                for (i, g) in gs.iter().enumerate() {
                    let w = markdown::text_width(g);
                    if cols + w > width && i > 0 {
                        break;
                    }
                    cols += w;
                    cut = i + 1;
                }
                lines.push(gs[..cut].concat());
                rest = &rest[byte_at(rest, cut)..];
            }
        }
    }
    lines
}

/// Byte offset of grapheme index `n` in `s` (or the end of the string).
fn byte_at(s: &str, n: usize) -> usize {
    markdown::graphemes(s)
        .iter()
        .take(n)
        .map(|g| g.len())
        .sum::<usize>()
}

/// Draw `text` clipped to the box `[x, x + width)` on `canvas` row `y`,
/// offset by the frame's body origin (`left` = 1 for the bare frame).
pub fn put_cell(canvas: &mut Canvas, left: usize, y: usize, slot: Slot, text: &str) {
    canvas.put(left + slot.x, y, &truncate(text, slot.width));
}

/// Draw `text` clipped to the box `[x, x + width)` with a style — the styled
/// twin of [`put_cell`], for a `<Text color=…>` inside a percentage column.
pub fn put_cell_styled(
    canvas: &mut Canvas,
    left: usize,
    y: usize,
    slot: Slot,
    text: &str,
    style: super::canvas::Style,
) {
    canvas.put_styled(left + slot.x, y, &truncate(text, slot.width), style);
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

    #[test]
    fn truncate_ellipsis_measures_wide_glyphs_in_columns() {
        assert_eq!(truncate_ellipsis("日本語", 4), "日…");
        assert_eq!(truncate_ellipsis("日本語", 6), "日本語");
    }

    #[test]
    fn wrap_text_breaks_between_graphemes_in_columns() {
        // CJK ideographs are two columns wide: two fit a four-column row.
        assert_eq!(wrap_text("日本語です", 4), vec!["日本", "語で", "す"]);
        // A ZWJ emoji cluster is one grapheme and is never split.
        assert_eq!(wrap_text("👨‍👩‍👧‍👦ab", 4), vec!["👨‍👩‍👧‍👦", "ab"]);
    }

    #[test]
    fn truncate_measures_wide_glyphs_in_columns() {
        assert_eq!(truncate("日本語abc", 4), "日本");
        assert_eq!(truncate("日本語", 5), "日本");
        assert_eq!(truncate("日本語", 6), "日本語");
    }
}
