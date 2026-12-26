//! Which blocks of a tall screen fit in the window (`src/tui/scroll.ts`).
//!
//! A screen taller than its window must render FEWER BLOCKS, not smaller ones:
//! a layout engine shrinks over-tall children, so rows overwrite each other and
//! the frame border tears. This module decides which block range is drawn, and
//! how many are hidden above and below for the "▲ 3 more" markers.
//!
//! Deliberately pure: no terminal, no drawing. The caller measures the window
//! and passes the row budget in.

/// First block index to render (inclusive), last (exclusive), and how many
/// blocks are hidden above and below the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollWindow {
    pub start: usize,
    pub end: usize,
    pub above: usize,
    pub below: usize,
}

/// The window of blocks that fits in `rows`, always containing `cursor`.
///
/// Grows from the cursor outward — DOWNWARD first, so moving into a list from
/// the top keeps the natural reading order — and always returns at least the
/// cursor's own block even when that block is taller than the whole window. A
/// screen showing one over-tall row beats a screen showing nothing.
///
/// Heights and `rows` are `i64` (the TS arithmetic is on JS numbers); a
/// negative height contributes nothing, and a cursor outside the list is
/// clamped, as `Math.min(Math.max(cursor, 0), n - 1)` does.
pub fn scroll_window(heights: &[i64], rows: i64, cursor: i64) -> ScrollWindow {
    let n = heights.len();
    if n == 0 {
        return ScrollWindow {
            start: 0,
            end: 0,
            above: 0,
            below: 0,
        };
    }
    let at = cursor.clamp(0, n as i64 - 1) as usize;
    let mut start = at;
    let mut end = at + 1;
    let mut used = heights[at];
    // Alternate outward so the cursor stays roughly where the eye expects it,
    // rather than pinned to an edge.
    let mut grew_down = true;
    let mut grew_up = true;
    while grew_down || grew_up {
        grew_down = false;
        grew_up = false;
        if end < n {
            let h = heights[end];
            if used + h <= rows {
                used += h;
                end += 1;
                grew_down = true;
            }
        }
        if start > 0 {
            let h = heights[start - 1];
            if used + h <= rows {
                used += h;
                start -= 1;
                grew_up = true;
            }
        }
    }
    ScrollWindow {
        start,
        end,
        above: start,
        below: n - end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_fits_when_the_window_is_big_enough() {
        let w = scroll_window(&[2, 2, 2], 100, 0);
        assert_eq!(
            w,
            ScrollWindow {
                start: 0,
                end: 3,
                above: 0,
                below: 0
            }
        );
    }

    #[test]
    fn drops_blocks_rather_than_shrinking_them() {
        // Ten 3-row blocks in a 10-row window: at most three can be shown.
        let heights = vec![3i64; 10];
        let w = scroll_window(&heights, 10, 0);
        let shown = w.end - w.start;
        assert!(shown <= 3, "shown {shown}");
        let used: i64 = heights[w.start..w.end].iter().sum();
        assert!(used <= 10, "used {used}");
    }

    #[test]
    fn the_cursor_is_always_inside_the_window() {
        let heights: Vec<i64> = (0..20).map(|i| (i % 3) + 1).collect();
        for cursor in 0..heights.len() as i64 {
            let w = scroll_window(&heights, 8, cursor);
            assert!(cursor >= w.start as i64);
            assert!((cursor as usize) < w.end);
        }
    }

    #[test]
    fn counts_what_it_hid_so_the_screen_can_say_so() {
        let heights = vec![4i64; 10];
        let w = scroll_window(&heights, 8, 5);
        assert_eq!(w.above, w.start);
        assert_eq!(w.below, 10 - w.end);
        assert!(w.above + w.below > 0);
    }

    #[test]
    fn a_block_taller_than_the_window_is_still_shown() {
        let w = scroll_window(&[2, 50, 2], 10, 1);
        assert_eq!(w.start, 1);
        assert_eq!(w.end, 2);
    }

    #[test]
    fn an_empty_list_is_not_a_crash() {
        assert_eq!(
            scroll_window(&[], 10, 0),
            ScrollWindow {
                start: 0,
                end: 0,
                above: 0,
                below: 0
            }
        );
    }

    #[test]
    fn a_cursor_outside_the_list_is_clamped() {
        let w = scroll_window(&[2, 2, 2], 100, 99);
        assert_eq!(w, scroll_window(&[2, 2, 2], 100, 2));
        let w = scroll_window(&[2, 2, 2], 100, -5);
        assert_eq!(w, scroll_window(&[2, 2, 2], 100, 0));
    }

    #[test]
    fn grows_downward_first_so_reading_order_is_natural() {
        // Three 3-row blocks in a 6-row window, cursor on the first: the row
        // below is shown, the one above does not exist.
        let w = scroll_window(&[3, 3, 3], 6, 0);
        assert_eq!(w.start, 0);
        assert_eq!(w.end, 2);
        assert_eq!(w.below, 1);
    }
}
