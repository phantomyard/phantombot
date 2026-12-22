//! The chat prompt box, as a pure module (`src/tui/promptBox.ts`).
//!
//! No React, no Ink, no I/O. The cursor is a GRAPHEME index into the text and
//! every edit (insert, backspace, delete, left, right, word and line moves)
//! is a pure function here. Rows come back pre-wrapped and capped
//! ([`MAX_PROMPT_ROWS`]) with the window following the cursor, so a long
//! paste grows the box to the cap, not the screen.
//!
//! Two invariants from the TS module carry over unchanged:
//!
//!  1. **What is measured is what is drawn** — the box wraps the text itself,
//!     grapheme by grapheme with `markdown::text_width`, instead of leaving
//!     the wrap to the renderer (which measured the text without the prefix,
//!     so the border sheared exactly when a line filled the box).
//!  2. **The cursor is drawn ON a cell**, never as a cell of its own, so the
//!     layout does not depend on where the cursor is — moving it never shifts
//!     or re-wraps the text.

use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use icu_properties::{CodePointMapData, CodePointMapDataBorrowed};

use crate::tui::markdown::{graphemes, js_space, text_width, Tone};

/// The prompt prefix, drawn on the first row only. Two columns wide.
const PREFIX: &str = "› ";
/// Continuation rows indent to align under the prefix.
const CONTINUATION_INDENT: &str = "  ";

/// The most input rows the box will show at once. The window follows the cursor.
pub const MAX_PROMPT_ROWS: usize = 6;

/// Editable text plus the cursor, as a grapheme index (`0 <= cursor <= graphemes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptState {
    pub text: String,
    pub cursor: usize,
}

pub fn prompt_state(text: &str) -> PromptState {
    PromptState {
        text: text.to_string(),
        cursor: grapheme_count(text),
    }
}

pub fn grapheme_count(text: &str) -> usize {
    graphemes(text).len()
}

fn clamp(state: PromptState) -> PromptState {
    let max = grapheme_count(&state.text);
    PromptState {
        text: state.text,
        cursor: state.cursor.min(max),
    }
}

/// Insert a chunk at the cursor. Newlines are CHARACTERS, never submits.
pub fn insert_at_cursor(state: &PromptState, chunk: &str) -> PromptState {
    if chunk.is_empty() {
        return state.clone();
    }
    let gs = graphemes(&state.text);
    let chunk_gs = graphemes(chunk);
    let at = state.cursor.min(gs.len());
    let mut next: Vec<&str> = Vec::with_capacity(gs.len() + chunk_gs.len());
    next.extend_from_slice(&gs[..at]);
    next.extend_from_slice(&chunk_gs);
    next.extend_from_slice(&gs[at..]);
    clamp(PromptState {
        text: next.concat(),
        cursor: at + chunk_gs.len(),
    })
}

/// Delete the grapheme BEFORE the cursor (backspace). No-op at the start.
pub fn backspace_at_cursor(state: &PromptState) -> PromptState {
    if state.cursor == 0 {
        return state.clone();
    }
    let gs = graphemes(&state.text);
    // TS slices with (cursor - 1, cursor); JS slice saturates at the length.
    let from = (state.cursor - 1).min(gs.len());
    let to = state.cursor.min(gs.len());
    let mut next: Vec<&str> = Vec::with_capacity(gs.len());
    next.extend_from_slice(&gs[..from]);
    next.extend_from_slice(&gs[to..]);
    clamp(PromptState {
        text: next.concat(),
        cursor: state.cursor - 1,
    })
}

/// Delete the grapheme AT the cursor (forward delete). No-op at the end.
pub fn delete_at_cursor(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    if state.cursor >= gs.len() {
        return state.clone();
    }
    let at = state.cursor;
    let mut next: Vec<&str> = Vec::with_capacity(gs.len());
    next.extend_from_slice(&gs[..at]);
    next.extend_from_slice(&gs[at + 1..]);
    clamp(PromptState {
        text: next.concat(),
        cursor: state.cursor,
    })
}

/// Move the cursor one grapheme left (← / ^b). Clamps at the start.
pub fn cursor_left(state: &PromptState) -> PromptState {
    clamp(PromptState {
        text: state.text.clone(),
        cursor: state.cursor.saturating_sub(1),
    })
}

/// Move the cursor one grapheme right (→ / ^f). Clamps at the end.
pub fn cursor_right(state: &PromptState) -> PromptState {
    clamp(PromptState {
        text: state.text.clone(),
        cursor: state.cursor + 1,
    })
}

/// Cursor to the start of the whole text (a second ^a).
pub fn cursor_home(state: &PromptState) -> PromptState {
    PromptState {
        text: state.text.clone(),
        cursor: 0,
    }
}

/// Cursor to the end of the whole text (a second ^e).
pub fn cursor_end(state: &PromptState) -> PromptState {
    PromptState {
        text: state.text.clone(),
        cursor: grapheme_count(&state.text),
    }
}

fn gc() -> CodePointMapDataBorrowed<'static, GeneralCategory> {
    CodePointMapData::<GeneralCategory>::new()
}

/// A word character, readline-style: letters, digits and their combining
/// marks. Everything else — whitespace, punctuation, "\n", emoji — separates
/// words, so word moves cross line boundaries on their own.
fn is_word(g: &str) -> bool {
    !g.is_empty()
        && g.chars().all(|c| {
            let cat = gc().get(c);
            GeneralCategoryGroup::Letter.contains(cat)
                || GeneralCategoryGroup::Number.contains(cat)
                || GeneralCategoryGroup::Mark.contains(cat)
        })
}

/// Whitespace, "\n" included: what ^w deletes back to, and where wrap breaks.
fn is_space(g: &str) -> bool {
    !g.is_empty() && g.chars().all(js_space)
}

/// Cursor to the start of the previous word (Alt-b / Alt-←), across lines.
pub fn cursor_word_left(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    let mut i = state.cursor.min(gs.len());
    while i > 0 && !is_word(gs[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word(gs[i - 1]) {
        i -= 1;
    }
    PromptState {
        text: state.text.clone(),
        cursor: i,
    }
}

/// Cursor to the end of the next word (Alt-f / Alt-→), across lines.
pub fn cursor_word_right(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    let mut i = state.cursor.min(gs.len());
    while i < gs.len() && !is_word(gs[i]) {
        i += 1;
    }
    while i < gs.len() && is_word(gs[i]) {
        i += 1;
    }
    PromptState {
        text: state.text.clone(),
        cursor: i,
    }
}

/// Cursor to the start of the current LOGICAL line (^a). Already there, it
/// goes to the start of the whole input — the old ^a, one press further.
pub fn cursor_line_start(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    let cur = state.cursor.min(gs.len());
    let mut i = cur;
    while i > 0 && gs[i - 1] != "\n" {
        i -= 1;
    }
    PromptState {
        text: state.text.clone(),
        cursor: if i == cur { 0 } else { i },
    }
}

/// Cursor to the end of the current LOGICAL line (^e). Already there, it goes
/// to the end of the whole input.
pub fn cursor_line_end(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    let cur = state.cursor.min(gs.len());
    let mut i = cur;
    while i < gs.len() && gs[i] != "\n" {
        i += 1;
    }
    PromptState {
        text: state.text.clone(),
        cursor: if i == cur { gs.len() } else { i },
    }
}

/// Delete graphemes `[from, to)` and leave the cursor at `from`. Nothing to
/// delete returns the state untouched.
///
/// The word and line deletes below are a cursor move plus this (issue #725),
/// so they can never disagree with the move they mirror; only ^w has a rule
/// of its own. There is no kill ring: deleted text is gone, and nothing binds ^y.
fn delete_range(state: &PromptState, from: usize, to: usize) -> PromptState {
    if from >= to {
        return state.clone();
    }
    let gs = graphemes(&state.text);
    let from = from.min(gs.len());
    let to = to.min(gs.len());
    if from >= to {
        return state.clone();
    }
    let mut next: Vec<&str> = Vec::with_capacity(gs.len());
    next.extend_from_slice(&gs[..from]);
    next.extend_from_slice(&gs[to..]);
    PromptState {
        text: next.concat(),
        cursor: from,
    }
}

/// The cursor clamped into the text.
fn cursor_in(state: &PromptState) -> usize {
    state.cursor.min(grapheme_count(&state.text))
}

/// Delete back to where Alt-b lands (Alt-Backspace, readline `backward-kill-word`).
pub fn delete_word_left(state: &PromptState) -> PromptState {
    delete_range(state, cursor_word_left(state).cursor, cursor_in(state))
}

/// Delete forward to where Alt-f lands (Alt-d, readline `kill-word`).
pub fn delete_word_right(state: &PromptState) -> PromptState {
    delete_range(state, cursor_in(state), cursor_word_right(state).cursor)
}

/// Delete back to the previous whitespace (^w, readline `unix-word-rubout`):
/// any spaces just before the cursor, then the run of non-space before them,
/// so a path or URL goes in one press where Alt-Backspace stops at each `/`.
/// "\n" is whitespace, so it crosses lines like the word moves do.
pub fn delete_whitespace_word_left(state: &PromptState) -> PromptState {
    let gs = graphemes(&state.text);
    let cur = state.cursor.min(gs.len());
    let mut i = cur;
    while i > 0 && is_space(gs[i - 1]) {
        i -= 1;
    }
    while i > 0 && !is_space(gs[i - 1]) {
        i -= 1;
    }
    delete_range(state, i, cur)
}

/// Delete back to where ^a lands (^u, readline `unix-line-discard`): the start
/// of the current line, and — already there — everything before the cursor,
/// the same double press as ^a.
pub fn delete_to_line_start(state: &PromptState) -> PromptState {
    delete_range(state, cursor_line_start(state).cursor, cursor_in(state))
}

// ------------------------------------------------------------------ rows

/// One drawn segment of a prompt row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSeg {
    pub text: String,
    /// The cursor cell: drawn in inverse video.
    pub caret: bool,
    pub tone: Option<Tone>,
}

impl PromptSeg {
    fn plain(text: &str) -> Self {
        PromptSeg {
            text: text.to_string(),
            caret: false,
            tone: None,
        }
    }
}

/// Columns available for text on the rows of logical line `index`.
fn line_budget(width: usize, index: usize) -> usize {
    let lead = if index == 0 {
        PREFIX
    } else {
        CONTINUATION_INDENT
    };
    width.saturating_sub(text_width(lead)).max(1)
}

/// Logical lines as grapheme ranges `[start, end)`, split on "\n".
fn logical_lines(gs: &[&str]) -> Vec<(usize, usize)> {
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for i in 0..=gs.len() {
        if i == gs.len() || gs[i] == "\n" {
            lines.push((start, i));
            start = i + 1;
        }
    }
    lines
}

/// One logical line laid out on rows of `budget` columns — independent of the
/// cursor, which is the whole point: the cursor is drawn ON a cell, never as a
/// cell of its own, so moving it can never shift or re-wrap the text.
///
/// Greedy word wrap. The text gets `budget - 1` columns; the last column is
/// kept free for the cursor cell when it sits past the text. Whitespace never
/// starts a wrapped row: at a break it HANGS on the row before it, undrawn
/// beyond the text columns. A word longer than a row is split between graphemes.
struct LineLayout<'a> {
    gs: Vec<&'a str>,
    /// Grapheme offset where each row starts.
    starts: Vec<usize>,
    row_of: Vec<usize>,
    col_of: Vec<usize>,
    /// Columns for text (the cursor may use one more).
    text_cols: usize,
}

fn layout_line<'a>(gs: Vec<&'a str>, budget: usize) -> LineLayout<'a> {
    let text_cols = budget.saturating_sub(1).max(1);
    let mut starts = vec![0usize];
    let mut row_of = vec![0usize; gs.len() + 1];
    let mut col_of = vec![0usize; gs.len() + 1];
    let mut row = 0usize;
    let mut used = 0usize;
    let new_row = |at: usize, row: &mut usize, used: &mut usize, starts: &mut Vec<usize>| {
        *row += 1;
        *used = 0;
        starts.push(at);
    };
    let mut i = 0usize;
    while i < gs.len() {
        if is_space(gs[i]) {
            row_of[i] = row;
            col_of[i] = used.min(text_cols);
            used += text_width(gs[i]);
            i += 1;
            continue;
        }
        let mut j = i;
        let mut word_w = 0usize;
        while j < gs.len() && !is_space(gs[j]) {
            word_w += text_width(gs[j]);
            j += 1;
        }
        if used > 0 && used + word_w > text_cols {
            new_row(i, &mut row, &mut used, &mut starts);
        }
        for k in i..j {
            let w = text_width(gs[k]);
            // Hard split; a lone cluster wider than a whole row is taken anyway.
            if used > 0 && used + w > text_cols {
                new_row(k, &mut row, &mut used, &mut starts);
            }
            row_of[k] = row;
            col_of[k] = used;
            used += w;
        }
        i = j;
    }
    row_of[gs.len()] = row;
    col_of[gs.len()] = used.min(text_cols);
    LineLayout {
        gs,
        starts,
        row_of,
        col_of,
        text_cols,
    }
}

/// Offsets a cursor can take on row `r`: `(first, last)`.
fn row_span(layout: &LineLayout, r: usize) -> (usize, usize) {
    let first = layout.starts[r];
    let last = if r + 1 < layout.starts.len() {
        layout.starts[r + 1] - 1
    } else {
        layout.gs.len()
    };
    (first, last)
}

/// Draw row `r` of a line; `caret` is a grapheme offset in the line, or -1.
fn draw_row(layout: &LineLayout, r: usize, caret: isize) -> Vec<PromptSeg> {
    let (first, last) = row_span(layout, r);
    let end = if r + 1 < layout.starts.len() {
        last + 1
    } else {
        last
    };
    let mut drawn_end = first;
    let mut used = 0usize;
    while drawn_end < end {
        let w = text_width(layout.gs[drawn_end]);
        if used > 0 && used + w > layout.text_cols {
            break;
        }
        used += w;
        drawn_end += 1;
    }
    let text = |a: usize, b: usize| layout.gs[a..b].concat();
    let mut segs: Vec<PromptSeg> = Vec::new();
    let push = |segs: &mut Vec<PromptSeg>, seg: PromptSeg| {
        if !seg.text.is_empty() {
            segs.push(seg);
        }
    };
    let caret_i = caret;
    if caret_i < first as isize || caret_i > last as isize {
        push(&mut segs, PromptSeg::plain(&text(first, drawn_end)));
    } else {
        let caret = caret_i as usize;
        if caret < drawn_end {
            // On a drawn grapheme: invert it. Whitespace (a tab, say) shows as
            // one plain cell so the cursor never changes a row's width.
            let g = layout.gs[caret];
            push(&mut segs, PromptSeg::plain(&text(first, caret)));
            segs.push(PromptSeg {
                text: if is_space(g) {
                    " ".to_string()
                } else {
                    g.to_string()
                },
                caret: true,
                tone: None,
            });
            push(&mut segs, PromptSeg::plain(&text(caret + 1, drawn_end)));
        } else {
            // Past the drawn text (end of line, or hanging whitespace): a solid
            // cell in the column reserved for it.
            push(&mut segs, PromptSeg::plain(&text(first, drawn_end)));
            segs.push(PromptSeg {
                text: " ".to_string(),
                caret: true,
                tone: None,
            });
        }
    }
    segs
}

/// The rows to draw for the input box, pre-wrapped to `width` columns.
///
/// The prefix sits on the first row only; continuation rows align under the
/// text. The layout ignores the cursor; the cursor inverts the cell it sits on.
/// More rows than [`MAX_PROMPT_ROWS`] are windowed so the cursor's row (or,
/// when idle, the last row) stays visible.
pub fn prompt_rows(text: &str, cursor: usize, width: usize, busy: bool) -> Vec<Vec<PromptSeg>> {
    let gs = graphemes(text);
    let cur = cursor.min(gs.len());
    let mut rows: Vec<Vec<PromptSeg>> = Vec::new();
    let mut caret_row: isize = -1;

    for (index, (start, end)) in logical_lines(&gs).into_iter().enumerate() {
        let layout = layout_line(gs[start..end].to_vec(), line_budget(width, index));
        let caret: isize = if !busy && cur >= start && cur <= end {
            (cur - start) as isize
        } else {
            -1
        };
        for r in 0..layout.starts.len() {
            if caret >= 0 && layout.row_of[caret as usize] == r {
                caret_row = rows.len() as isize;
            }
            // Only the FIRST row overall carries the prefix; later rows indent.
            let lead = if rows.is_empty() {
                PromptSeg {
                    text: PREFIX.to_string(),
                    caret: false,
                    tone: Some(Tone::Accent),
                }
            } else {
                PromptSeg::plain(CONTINUATION_INDENT)
            };
            let row_caret = if caret >= 0 && layout.row_of[caret as usize] == r {
                caret
            } else {
                -1
            };
            let mut row = vec![lead];
            row.extend(draw_row(&layout, r, row_caret));
            rows.push(row);
        }
    }

    if rows.len() > MAX_PROMPT_ROWS {
        let focus = if caret_row >= 0 {
            caret_row as usize
        } else {
            rows.len() - 1
        };
        let want_start = focus as isize - (MAX_PROMPT_ROWS as isize - 1);
        let start = want_start
            .max(0)
            .min((rows.len() - MAX_PROMPT_ROWS) as isize) as usize;
        return rows[start..start + MAX_PROMPT_ROWS].to_vec();
    }
    rows
}

/// A vertical move: the new state plus the goal column to carry into the next ↑↓.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerticalMove {
    pub state: PromptState,
    /// Display column the user is aiming for; kept across short rows.
    pub goal: usize,
}

/// Move the cursor one VISUAL row up or down — wrapped rows count, not just
/// "\n" — keeping the goal column (Emacs' goal column / `line-move-visual`).
///
/// Returns `None` when the cursor is already on the first (↑) or last (↓)
/// row: that is the caller's cue to scroll the transcript instead.
///
/// `width` is the SAME width given to [`prompt_rows`], so the rows walked are
/// the rows drawn. `goal` is the column carried over from the previous
/// vertical move; `None` starts from the cursor's own column. Columns are
/// display columns, so an emoji counts 2 and the cursor never lands inside one.
pub fn cursor_vertical(
    state: &PromptState,
    width: usize,
    dir: i32,
    goal: Option<usize>,
) -> Option<VerticalMove> {
    let gs = graphemes(&state.text);
    let cur = state.cursor.min(gs.len());
    let lines = logical_lines(&gs);
    let li = lines
        .iter()
        .position(|&(start, end)| cur >= start && cur <= end)
        .unwrap_or(lines.len() - 1);
    let layout_of = |i: usize| -> LineLayout<'_> {
        let (start, end) = lines[i];
        layout_line(gs[start..end].to_vec(), line_budget(width, i))
    };

    let here = layout_of(li);
    let off = cur - lines[li].0;
    let row = here.row_of[off];
    let want = goal.unwrap_or(here.col_of[off]);

    let (ti, target_row): (usize, usize) = if dir < 0 {
        if row > 0 {
            (li, row - 1)
        } else if li > 0 {
            let above = layout_of(li - 1);
            (li - 1, above.starts.len() - 1)
        } else {
            return None;
        }
    } else if row + 1 < here.starts.len() {
        (li, row + 1)
    } else if li + 1 < lines.len() {
        (li + 1, 0)
    } else {
        return None;
    };
    let target = layout_of(ti);

    // Nearest offset first (↑ walks the row right-to-left, ↓ left-to-right);
    // prefer the rightmost column not past the goal, else — the whole row
    // starts past it, a wide glyph — the leftmost. Ties keep the nearest.
    let (first, last) = row_span(&target, target_row);
    let mut best: Option<(usize, usize)> = None;
    let offsets: Box<dyn Iterator<Item = usize>> = if dir < 0 {
        Box::new((first..=last).rev())
    } else {
        Box::new(first..=last)
    };
    for o in offsets {
        let col = target.col_of[o];
        let better = match best {
            None => true,
            Some((_, best_col)) => {
                if best_col > want {
                    col < best_col
                } else {
                    col <= want && col > best_col
                }
            }
        };
        if better {
            best = Some((o, col));
        }
    }
    let (offset, _) = best?;
    Some(VerticalMove {
        state: PromptState {
            text: state.text.clone(),
            cursor: lines[ti].0 + offset,
        },
        goal: want,
    })
}

/// One visual row up (↑ / ^p). `None` = already on the first row.
pub fn cursor_up(state: &PromptState, width: usize, goal: Option<usize>) -> Option<VerticalMove> {
    cursor_vertical(state, width, -1, goal)
}

/// One visual row down (↓ / ^n). `None` = already on the last row.
pub fn cursor_down(state: &PromptState, width: usize, goal: Option<usize>) -> Option<VerticalMove> {
    cursor_vertical(state, width, 1, goal)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------------------------------------------------- cursor ops

    #[test]
    fn inserts_at_the_cursor_not_just_at_the_end() {
        let s = insert_at_cursor(
            &PromptState {
                text: "helo".into(),
                cursor: 3,
            },
            "l",
        );
        assert_eq!(s.text, "hello");
        assert_eq!(s.cursor, 4);
    }

    #[test]
    fn backspace_deletes_before_the_cursor_only() {
        let s = backspace_at_cursor(&PromptState {
            text: "hello".into(),
            cursor: 3,
        });
        assert_eq!(s.text, "helo");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn backspace_at_the_start_is_a_noop() {
        let s = backspace_at_cursor(&PromptState {
            text: "hello".into(),
            cursor: 0,
        });
        assert_eq!(s.text, "hello");
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn backspace_clamps_an_out_of_range_cursor_like_the_ts_slices() {
        // TS: slice(0, cursor - 1) + slice(cursor) then clamp.
        let s = backspace_at_cursor(&PromptState {
            text: "ab".into(),
            cursor: 7,
        });
        assert_eq!(s.text, "ab");
        assert_eq!(s.cursor, 2);
        // Empty text with a stale cursor must not underflow.
        let e = backspace_at_cursor(&PromptState {
            text: String::new(),
            cursor: 1,
        });
        assert_eq!(e.text, "");
        assert_eq!(e.cursor, 0);
    }

    #[test]
    fn u0085_is_not_whitespace_like_js() {
        // JS \s excludes U+0085 NEL; Unicode White_Space includes it.
        let a = delete_whitespace_word_left(&PromptState {
            text: "a\u{0085}b c".into(),
            cursor: 4,
        });
        assert_eq!(a.text, "c");
        assert_eq!(a.cursor, 0);
        let b = delete_whitespace_word_left(&PromptState {
            text: "a\u{0085}b c".into(),
            cursor: 3,
        });
        assert_eq!(b.text, " c");
        assert_eq!(b.cursor, 0);
        // And it does not open a wrap break.
        let rows = prompt_rows("a\u{0085}b c", 5, W, true);
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn forward_delete_removes_the_grapheme_at_the_cursor() {
        let s = delete_at_cursor(&PromptState {
            text: "hello".into(),
            cursor: 1,
        });
        assert_eq!(s.text, "hllo");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn forward_delete_at_the_end_is_a_noop() {
        let s = delete_at_cursor(&PromptState {
            text: "hello".into(),
            cursor: 5,
        });
        assert_eq!(s.text, "hello");
        assert_eq!(s.cursor, 5);
    }

    #[test]
    fn left_right_clamp_at_the_edges() {
        let at = |t: &str, c: usize| PromptState {
            text: t.into(),
            cursor: c,
        };
        assert_eq!(cursor_left(&at("ab", 0)).cursor, 0);
        assert_eq!(cursor_right(&at("ab", 2)).cursor, 2);
        assert_eq!(cursor_left(&at("ab", 2)).cursor, 1);
        assert_eq!(cursor_right(&at("ab", 0)).cursor, 1);
    }

    #[test]
    fn cursor_is_a_grapheme_index_an_emoji_is_one_unit() {
        // "🎉x" — the emoji is 2 UTF-16 units but ONE grapheme.
        let s = prompt_state("🎉x");
        assert_eq!(s.cursor, 2);
        let left = cursor_left(&s);
        assert_eq!(left.cursor, 1);
        // backspace at cursor 1 removes the whole emoji, not half of it.
        let bs = backspace_at_cursor(&PromptState {
            text: "🎉x".into(),
            cursor: 1,
        });
        assert_eq!(bs.text, "x");
    }

    #[test]
    fn inserting_an_emoji_lands_the_cursor_past_it_whole() {
        let s = insert_at_cursor(&prompt_state(""), "🎉x");
        assert_eq!(s.text, "🎉x");
        assert_eq!(s.cursor, 2);
        let more = insert_at_cursor(&s, "!");
        assert_eq!(more.text, "🎉x!");
        assert_eq!(more.cursor, 3);
    }

    #[test]
    fn newlines_are_characters() {
        let s = insert_at_cursor(&prompt_state("ab"), "\nc");
        assert_eq!(s.text, "ab\nc");
        assert_eq!(s.cursor, 4);
    }

    #[test]
    fn home_and_end() {
        assert_eq!(cursor_home(&prompt_state("abc")).cursor, 0);
        assert_eq!(cursor_end(&prompt_state("abc")).cursor, 3);
    }

    #[test]
    fn word_moves_cross_lines_and_marks_word_boundaries() {
        let s = prompt_state("one two-three");
        // from the end: back to the start of "three"
        let left = cursor_word_left(&s);
        assert_eq!(left.cursor, 8);
        let again = cursor_word_left(&left);
        assert_eq!(again.cursor, 4);
        let right = cursor_word_right(&again);
        assert_eq!(right.cursor, 7);
        // newline separates words
        let multi = prompt_state("ab\ncd");
        assert_eq!(cursor_word_left(&multi).cursor, 3);
    }

    #[test]
    fn line_start_and_end_double_press() {
        let s = PromptState {
            text: "ab\ncd".into(),
            cursor: 4,
        };
        // inside line 2: to its start
        assert_eq!(cursor_line_start(&s).cursor, 3);
        // already at the start of line 2: to the very start
        let at_start = PromptState {
            text: "ab\ncd".into(),
            cursor: 3,
        };
        assert_eq!(cursor_line_start(&at_start).cursor, 0);
        assert_eq!(cursor_line_end(&s).cursor, 5);
        let at_end = PromptState {
            text: "ab\ncd".into(),
            cursor: 5,
        };
        assert_eq!(cursor_line_end(&at_end).cursor, 5);
        let first = PromptState {
            text: "ab\ncd".into(),
            cursor: 0,
        };
        assert_eq!(cursor_line_end(&first).cursor, 2);
    }

    #[test]
    fn word_and_whitespace_deletes() {
        let s = prompt_state("one two-three");
        let d = delete_word_left(&s);
        assert_eq!(d.text, "one two-");
        assert_eq!(d.cursor, 8);
        let fwd = delete_word_right(&PromptState {
            text: "one two".into(),
            cursor: 0,
        });
        assert_eq!(fwd.text, " two");
        // ^w: whole path in one press
        let path = delete_whitespace_word_left(&prompt_state("see /a/b/c.txt"));
        assert_eq!(path.text, "see ");
        // ^u: to the start of the line, double press to the start
        let line = delete_to_line_start(&PromptState {
            text: "ab\ncd".into(),
            cursor: 4,
        });
        assert_eq!(line.text, "ab\nd");
        let all = delete_to_line_start(&PromptState {
            text: "ab\ncd".into(),
            cursor: 3,
        });
        assert_eq!(all.text, "cd");
    }

    // ---------------------------------------------------------- rendering

    fn flat(rows: &[Vec<PromptSeg>]) -> String {
        rows.iter()
            .flat_map(|r| r.iter())
            .map(|s| s.text.as_str())
            .collect()
    }

    const W: usize = 20; // inner width for tests

    #[test]
    fn empty_box_draws_the_prefix_and_caret() {
        let rows = prompt_rows("", 0, W, false);
        assert_eq!(rows.len(), 1);
        let text = flat(&rows);
        assert!(text.contains('›'), "{text}");
        assert!(rows[0].iter().any(|s| s.caret));
        // The empty box still shows a caret cell: prefix width + 1.
        let caret: Vec<&PromptSeg> = rows[0].iter().filter(|s| s.caret).collect();
        assert_eq!(caret.len(), 1);
        assert_eq!(caret[0].text, " ");
        assert_eq!(text_width(&text), text_width("› ") + 1);
    }

    #[test]
    fn prefix_on_the_first_row_only_continuation_rows_indent() {
        let text = "aaaa bbbb cccc dddd eeee ffff gggg";
        let rows = prompt_rows(text, text.len(), W, false);
        assert!(rows.len() > 1);
        assert_eq!(rows[0][0].text, "› ");
        assert_eq!(rows[1][0].text, "  ");
    }

    #[test]
    fn no_row_exceeds_the_width_budget() {
        let text = "word ".repeat(40) + "🎉🎉🎉 supercalifragilisticexpialidocious";
        let rows = prompt_rows(&text, text.chars().count(), W, false);
        for row in &rows {
            assert!(!row.is_empty());
            // THE assertion the no-shear claim rests on: what is measured here
            // is exactly what the terminal draws, so a row must fit its budget.
            let line_width: usize = row.iter().map(|s| text_width(&s.text)).sum();
            assert!(line_width <= W, "{line_width} > {W}: {:?}", row);
        }
        assert_eq!(rows.len(), MAX_PROMPT_ROWS); // capped, windowed
    }

    #[test]
    fn the_last_column_is_reserved_for_the_cursor_cell_past_the_text() {
        // 18 columns after the 2-col prefix at width 20: 17 for text + 1 cursor.
        let text = "x".repeat(17);
        let rows = prompt_rows(&text, text.len(), W, false);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].iter().any(|s| s.caret));
        // an 18th char wraps — wherever the cursor is.
        let text18 = format!("{text}x");
        assert_eq!(prompt_rows(&text18, 0, W, false).len(), 2);
        let rows2 = prompt_rows(&text18, text18.len(), W, false);
        assert_eq!(rows2.len(), 2);
        assert!(rows2[1].iter().any(|s| s.caret));
    }

    #[test]
    fn caret_renders_mid_text_when_the_cursor_moves_left() {
        let rows = prompt_rows("hello", 2, W, false);
        let segs: Vec<&PromptSeg> = rows.iter().flat_map(|r| r.iter()).collect();
        let caret_idx = segs.iter().position(|s| s.caret).unwrap();
        let before: String = segs[..caret_idx].iter().map(|s| s.text.as_str()).collect();
        assert!(before.contains("he"), "{before}");
        assert!(!before.contains("llo"), "{before}");
    }

    #[test]
    fn multi_line_input_caret_after_a_newline_opens_a_new_row() {
        let rows = prompt_rows("ab\ncd", 5, W, false);
        let last = rows.last().unwrap();
        assert!(last.iter().any(|s| s.caret));
        let joined: String = last.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("cd"), "{joined}");
    }

    #[test]
    fn windowing_follows_the_cursor() {
        let text = (0..20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let at_start = prompt_rows(&text, 0, W, false);
        assert!(at_start[0].iter().any(|s| s.caret));
        let end = grapheme_count(&text);
        let at_end = prompt_rows(&text, end, W, false);
        assert!(at_end.last().unwrap().iter().any(|s| s.caret));
        assert_eq!(at_end.len(), MAX_PROMPT_ROWS);
    }

    #[test]
    fn busy_hides_the_caret_but_keeps_the_rows() {
        let rows = prompt_rows("hello", 2, W, true);
        assert!(!rows.iter().flat_map(|r| r.iter()).any(|s| s.caret));
        assert!(!rows.is_empty());
    }

    // ---------------------------------------------------------- vertical

    #[test]
    fn vertical_moves_walk_wrapped_rows_and_keep_the_goal_column() {
        // width 20 -> 18 text cols on row 0 (prefix); a 25-char line wraps.
        let text = "abcdefghijklmnopqrstuvwxy"; // 25 graphemes
        let s = PromptState {
            text: text.into(),
            cursor: 3,
        };
        let down = cursor_down(&s, W, None).unwrap();
        // row 2 starts at grapheme 17; goal column 3 lands at offset 20
        assert_eq!(down.state.cursor, 20);
        assert_eq!(down.goal, 3);
        let up = cursor_up(&down.state, W, Some(down.goal)).unwrap();
        assert_eq!(up.state.cursor, 3);
        // at the first row there is nowhere to go up
        assert!(cursor_up(&s, W, None).is_none());
        // at the end of the text there is nowhere to go down
        let end = prompt_state(text);
        assert!(cursor_down(&end, W, None).is_none());
    }

    #[test]
    fn vertical_moves_cross_logical_lines() {
        let s = PromptState {
            text: "ab\ncdef".into(),
            cursor: 1,
        };
        let down = cursor_down(&s, W, None).unwrap();
        assert_eq!(down.state.cursor, 4); // start of "cdef" (offset 1 into line 2)
        assert_eq!(down.goal, 1);
        let up = cursor_up(&down.state, W, Some(down.goal)).unwrap();
        assert_eq!(up.state.cursor, 1);
    }

    #[test]
    fn vertical_move_lands_on_the_closest_column_not_inside_a_wide_glyph() {
        // line 1 "ab", line 2 "🎉🎉🎉🎉" (8 cols) — goal 5 from a longer first line.
        let s = PromptState {
            text: "abcdefgh\n🎉🎉🎉🎉".into(),
            cursor: 5, // col 5 on line 1
        };
        let down = cursor_down(&s, W, None).unwrap();
        // cols on line 2 are 0,2,4,6,8 — the rightmost not past 5 is 4 (offset 2)
        assert_eq!(down.state.cursor, 9 + 2);
        assert_eq!(down.goal, 5);
    }
}
