//! Which slice of a log stream is on screen, and how far it is from the tail
//! (`src/tui/logViewport.ts`), R8.
//!
//! The System log pane used to render `filtered.slice(-rows)` — the newest
//! screenful and nothing else. After #478 the pane reads real sinks (a 5000
//! line ring, 2000 line file reads, whole task histories), so "newest
//! screenful only" quietly made almost everything it had just read unreachable:
//! the lines existed, the pane could not show them.
//!
//! This is the missing viewport. It is anchored to the TAIL rather than to a
//! cursor, because that is how a log reader behaves: you sit at the bottom
//! watching new lines land, you scroll UP to read history, and you expect a
//! way back to live. `offset` is therefore "lines above the tail", with 0
//! meaning "following".
//!
//! [`super::dashboard::scroll_window`] solves a different problem — a cursor
//! moving through variable-height blocks — so it is not reused here; every log
//! row is one line and there is no selection to keep visible.
//!
//! Deliberately pure: no terminal, no screen. The caller measures the window
//! and passes the row budget in.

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
pub fn tail_viewport(total: usize, rows: usize, offset: i64) -> LogViewport {
    let height = rows.max(1);
    let count = total;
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
    let clamped = clamp_offset(offset, count, height);
    let end = count - clamped;
    let start = end.saturating_sub(height);
    LogViewport {
        start,
        end,
        above: start,
        below: count - end,
        following: clamped == 0,
        offset: clamped,
    }
}

/// The largest offset that still leaves the oldest line on screen.
pub fn max_offset(total: usize, rows: usize) -> usize {
    total.saturating_sub(rows.max(1))
}

fn clamp_offset(offset: i64, total: usize, rows: usize) -> usize {
    let floor = offset.max(0);
    let max = max_offset(total, rows);
    (floor as u64).min(max as u64) as usize
}

/// Move the viewport by `delta` lines (positive = back in time), clamped.
///
/// Clamping HERE, not only at render time, is what keeps the keyboard honest:
/// if holding the up arrow past the oldest line inflated the offset, it would
/// then take exactly as many down presses to get back to live, and the pane
/// would look frozen while the user pressed a key that plainly does something.
pub fn nudge_offset(current: i64, delta: i64, total: usize, rows: usize) -> i64 {
    clamp_offset(current.saturating_add(delta), total, rows) as i64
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
        assert_eq!(view.offset, 0);
    }

    #[test]
    fn scrolling_back_moves_the_window_off_the_tail() {
        let view = tail_viewport(100, 10, 25);
        assert_eq!(view.start, 65);
        assert_eq!(view.end, 75);
        assert_eq!(view.below, 25);
        assert!(!view.following);
        assert_eq!(view.offset, 25);
    }

    #[test]
    fn the_oldest_line_is_reachable_and_the_window_never_runs_off_the_top() {
        let view = tail_viewport(100, 10, max_offset(100, 10) as i64);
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
        assert_eq!(view.offset, 0);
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
        assert_eq!(view.below, 2);
    }

    #[test]
    fn a_zero_row_budget_is_treated_as_one_line() {
        let view = tail_viewport(10, 0, 0);
        assert_eq!(view.start, 9);
        assert_eq!(view.end, 10);
        assert_eq!(max_offset(10, 0), 9);
    }

    #[test]
    fn nudge_clamps_at_the_oldest_line_so_held_keys_do_not_inflate_the_offset() {
        assert_eq!(nudge_offset(90, 1, 100, 10), 90);
        assert_eq!(nudge_offset(90, 40, 100, 10), 90);
    }

    #[test]
    fn nudge_clamps_at_the_tail_rather_than_going_negative() {
        assert_eq!(nudge_offset(3, -10, 100, 10), 0);
        assert_eq!(nudge_offset(-5, -1, 100, 10), 0);
    }

    #[test]
    fn nudge_moves_by_whole_pages_in_both_directions() {
        assert_eq!(nudge_offset(0, 9, 100, 10), 9);
        assert_eq!(nudge_offset(9, -9, 100, 10), 0);
    }
}
