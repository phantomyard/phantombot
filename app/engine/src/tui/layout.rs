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
}
