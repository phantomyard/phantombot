//! Which slice of a log stream is on screen, and how far it is from the tail
//! (`src/tui/logViewport.ts`).
//!
//! The System log pane reads real sinks (a 5000-line ring, 2000-line file
//! reads, whole task histories). Rendering the newest screenful only would
//! make everything else unreadable, so this is the viewport: anchored to the
//! TAIL rather than to a cursor, because that is how a log reader behaves —
//! you sit at the bottom watching new lines land, scroll UP to read history,
//! and want a way back to live. `offset` is therefore "lines above the tail",
//! with 0 meaning "following".
//!
//! Deliberately pure: no terminal, no drawing. The caller measures the window
//! and passes the row budget in.
//!
//! Counts are `i64` because the TS arithmetic is on JS numbers: `rows` and
//! `total` are floored and clamped the same way here (a non-positive row
//! budget is one row, a negative stream is empty), and `offset`/`delta` may be
//! negative. The one thing Rust cannot express is a non-finite offset (NaN /
//! Infinity), which the TS helper clamps to 0.

/// The window of `rows` lines sitting `offset` lines above the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogViewport {
    /// First line index to render, inclusive.
    pub start: usize,
    /// Last line index to render, exclusive.
    pub end: usize,
    /// Lines hidden above and below the window, for the scroll markers.
    pub above: usize,
    pub below: usize,
    /// True when the window is pinned to the newest line.
    pub following: bool,
    /// `offset` clamped to what this many lines can actually offer.
    pub offset: usize,
}

/// The window of `rows` lines sitting `offset` lines above the tail.
///
/// The offset is clamped rather than rejected, so a viewport survives the
/// stream SHRINKING underneath it (a reload returning fewer lines, a filter
/// being tightened): the pane slides back toward the tail instead of showing
/// an empty window with a stale scroll position.
pub fn tail_viewport(total: i64, rows: i64, offset: i64) -> LogViewport {
    let height = rows.max(1);
    let count = total.max(0);
    if count == 0 {
        return LogViewport {
            start: 0,
            end: 0,
            above: 0,
            below: 0,
            following: true,
            offset: 0,
        };
    }
    let clamped = clamp_offset(offset, total, rows);
    let end = (count - clamped) as usize;
    let start = end.saturating_sub(height as usize);
    LogViewport {
        start,
        end,
        above: start,
        below: (count as usize) - end,
        following: clamped == 0,
        offset: clamped as usize,
    }
}

/// The largest offset that still leaves the oldest line on screen.
pub fn max_offset(total: i64, rows: i64) -> i64 {
    (total - rows.max(1)).max(0)
}

fn clamp_offset(offset: i64, total: i64, rows: i64) -> i64 {
    offset.max(0).min(max_offset(total, rows))
}

/// Move the viewport by `delta` lines (positive = back in time), clamped.
///
/// Clamping HERE, not only at render time, is what keeps the keyboard honest:
/// if holding the up arrow past the oldest line inflated the offset, it would
/// then take exactly as many down presses to get back to live, and the pane
/// would look frozen while the user pressed a key that plainly does something.
pub fn nudge_offset(current: i64, delta: i64, total: i64, rows: i64) -> i64 {
    clamp_offset(current.saturating_add(delta), total, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_tail_at_offset_zero() {
        let view = tail_viewport(100, 10, 0);
        assert_eq!(view.start, 90);
        assert_eq!(view.end, 100);
        assert_eq!(view.above, 90);
        assert_eq!(view.below, 0);
        assert!(view.following);
    }

    #[test]
    fn scrolling_back_moves_the_window_off_the_tail() {
        let view = tail_viewport(100, 10, 25);
        assert_eq!(view.start, 65);
        assert_eq!(view.end, 75);
        assert_eq!(view.below, 25);
        assert!(!view.following);
    }

    #[test]
    fn the_oldest_line_is_reachable_and_the_window_never_runs_off_the_top() {
        let view = tail_viewport(100, 10, max_offset(100, 10));
        assert_eq!(view.start, 0);
        assert_eq!(view.end, 10);
        assert_eq!(view.above, 0);
        assert_eq!(view.below, 90);
    }

    #[test]
    fn a_stream_shorter_than_the_window_is_shown_whole_and_stays_following() {
        let view = tail_viewport(4, 10, 7);
        assert_eq!(view.start, 0);
        assert_eq!(view.end, 4);
        assert_eq!(view.above, 0);
        assert_eq!(view.below, 0);
        assert!(view.following);
    }

    #[test]
    fn an_empty_stream_yields_an_empty_window_rather_than_a_negative_one() {
        assert_eq!(
            tail_viewport(0, 10, 5),
            LogViewport {
                start: 0,
                end: 0,
                above: 0,
                below: 0,
                following: true,
                offset: 0,
            }
        );
    }

    // A reload returning fewer lines must not strand the pane on an offset that
    // no longer exists — it slides back toward live instead of going blank.
    #[test]
    fn a_shrinking_stream_re_clamps_a_stale_offset() {
        let view = tail_viewport(12, 10, 500);
        assert_eq!(view.start, 0);
        assert_eq!(view.end, 10);
        assert_eq!(view.offset, 2);
    }

    #[test]
    fn a_zero_or_negative_row_budget_still_renders_one_row() {
        let view = tail_viewport(10, 0, 0);
        assert_eq!(view.start, 9);
        assert_eq!(view.end, 10);
        assert!(view.following);
    }

    #[test]
    fn nudge_clamps_at_the_oldest_line_so_held_keys_do_not_inflate_the_offset() {
        assert_eq!(nudge_offset(90, 1, 100, 10), 90);
        assert_eq!(nudge_offset(90, 40, 100, 10), 90);
    }

    #[test]
    fn nudge_clamps_at_the_tail_rather_than_going_negative() {
        assert_eq!(nudge_offset(3, -10, 100, 10), 0);
    }

    #[test]
    fn nudge_moves_by_whole_pages_in_both_directions() {
        assert_eq!(nudge_offset(0, 9, 100, 10), 9);
        assert_eq!(nudge_offset(9, -9, 100, 10), 0);
    }
}
