//! The chat prompt box, as a pure module (`src/tui/promptBox.ts`), R8.
//!
//! Two problems this solves, one root cause each:
//!
//!  1. **Cursor position.** The box used to hold a bare string with the caret
//!     glued to the end. The cursor is now a grapheme index into the text, and
//!     every edit (insert, backspace, delete, left, right) is a pure function
//!     here.
//!  2. **The deformed frame.** The box used to render the input as one node
//!     inside a bordered row next to the `› ` prefix glyph, and let the layout
//!     wrap it. The wrapper measures the text node WITHOUT the prefix (and the
//!     caret), while the terminal wraps what was actually drawn — the two
//!     disagree by the prefix width, and the border shears exactly when a
//!     line fills the box. Here we do the wrapping OURSELF, grapheme by
//!     grapheme with the transcript's width measure (`markdown.rs`), so what
//!     is measured is what is drawn.
//!
//! The cursor is drawn ON a cell in inverse video, never as a cell of its own
//! (issue #677), so the layout does not depend on where the cursor is: moving
//! it never shifts or re-wraps the text.
//!
//! Rows come back pre-wrapped and capped (`MAX_PROMPT_ROWS`), with the window
//! following the cursor: a long paste grows the box to the cap, not the
//! screen.

use super::markdown::{graphemes, text_width, Tone};

/// The prompt prefix, drawn on the first row only. Two columns wide.
pub const PREFIX: &str = "› ";
/// Continuation rows indent to align under the prefix.
const CONTINUATION_INDENT: &str = "  ";

/// The most input rows the box will show at once. The window follows the cursor.
pub const MAX_PROMPT_ROWS: usize = 6;

/// Editable text plus the cursor, as a grapheme index (0 ≤ cursor ≤ graphemes).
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
    let cursor = state.cursor.min(grapheme_count(&state.text));
    PromptState {
        text: state.text,
        cursor,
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
    let cursor = state.cursor.saturating_add(chunk_gs.len());
    clamp(PromptState {
        text: next.join(""),
        cursor,
    })
}

/// Delete the grapheme BEFORE the cursor (backspace). No-op at the start.
pub fn backspace_at_cursor(state: &PromptState) -> PromptState {
    if state.cursor == 0 {
        return state.clone();
    }
    let gs = graphemes(&state.text);
    let left = (state.cursor - 1).min(gs.len());
    let right = state.cursor.min(gs.len());
    let mut next: Vec<&str> = Vec::with_capacity(gs.len());
    next.extend_from_slice(&gs[..left]);
    next.extend_from_slice(&gs[right..]);
    clamp(PromptState {
        text: next.join(""),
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
    next.extend_from_slice(&gs[(at + 1).min(gs.len())..]);
    clamp(PromptState {
        text: next.join(""),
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
        cursor: state.cursor.saturating_add(1),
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

/// A word character, readline-style: letters, digits and their combining
/// marks (`/^[\p{L}\p{N}\p{M}]+$/u`). Everything else — whitespace,
/// punctuation, "\n", emoji — separates words, so word moves cross line
/// boundaries on their own.
fn is_word(g: &str) -> bool {
    !g.is_empty() && g.chars().all(is_word_char)
}

fn is_word_char(c: char) -> bool {
    use icu_properties::props::GeneralCategory as G;
    let gc = icu_properties::CodePointMapData::<G>::new().get(c);
    matches!(
        gc,
        G::UppercaseLetter
            | G::LowercaseLetter
            | G::TitlecaseLetter
            | G::ModifierLetter
            | G::OtherLetter
            | G::DecimalNumber
            | G::LetterNumber
            | G::OtherNumber
            | G::NonspacingMark
            | G::SpacingMark
            | G::EnclosingMark
    )
}

/// Whitespace, "\n" included (`/^\s+$/`): what ^w deletes back to, and where
/// wrap breaks. ECMAScript `\s`, so U+FEFF counts and U+0085 does not.
fn is_space(g: &str) -> bool {
    !g.is_empty() && g.chars().all(super::markdown::js_space)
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

/// Delete graphemes [from, to) and leave the cursor at `from`. Nothing to
/// delete returns the state untouched.
///
/// The word and line deletes below are a cursor move plus this (issue #725),
/// so they can never disagree with the move they mirror; only ^w has a rule
/// of its own. There is no kill ring: deleted text is gone, and nothing
/// binds ^y.
fn delete_range(state: &PromptState, from: usize, to: usize) -> PromptState {
    if from >= to {
        return state.clone();
    }
    let gs = graphemes(&state.text);
    let from = from.min(gs.len());
    let to = to.min(gs.len());
    let mut next: Vec<&str> = Vec::with_capacity(gs.len());
    next.extend_from_slice(&gs[..from]);
    next.extend_from_slice(&gs[to..]);
    PromptState {
        text: next.join(""),
        cursor: from,
    }
}

/// The cursor clamped into the text.
fn cursor_in(state: &PromptState) -> usize {
    state.cursor.min(grapheme_count(&state.text))
}

/// Delete back to where Alt-b lands (Alt-Backspace, readline `backward-kill-word`).
pub fn delete_word_left(state: &PromptState) -> PromptState {
    let to = cursor_word_left(state).cursor;
    let from = cursor_in(state);
    delete_range(state, to, from)
}

/// Delete forward to where Alt-f lands (Alt-d, readline `kill-word`).
pub fn delete_word_right(state: &PromptState) -> PromptState {
    let from = cursor_in(state);
    let to = cursor_word_right(state).cursor;
    delete_range(state, from, to)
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
    let from = cursor_line_start(state).cursor;
    let to = cursor_in(state);
    delete_range(state, from, to)
}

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
    let lead = text_width(if index == 0 {
        PREFIX
    } else {
        CONTINUATION_INDENT
    }) as isize;
    (width as isize - lead).max(1) as usize
}

/// Logical lines as grapheme ranges [start, end), split on "\n".
fn logical_lines(gs: &[&str]) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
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
/// kept free for the cursor cell when it sits past the text (end of the line,
/// or on whitespace that hangs past the edge). Whitespace never starts a
/// wrapped row: at a break it HANGS on the row before it, undrawn beyond the
/// text columns. A word longer than a row is split between graphemes.
///
/// `row_of[o]` / `col_of[o]` give the row and display column of a cursor at
/// grapheme offset `o` (0 ≤ o ≤ length), so drawing and ↑↓ read the same map.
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
    let mut row = 0usize;
    let mut used = 0usize;
    let mut row_of = vec![0usize; gs.len() + 1];
    let mut col_of = vec![0usize; gs.len() + 1];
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
            row += 1;
            used = 0;
            starts.push(i);
        }
        for k in i..j {
            let w = text_width(gs[k]);
            // Hard split; a lone cluster wider than a whole row is taken anyway.
            if used > 0 && used + w > text_cols {
                row += 1;
                used = 0;
                starts.push(k);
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

/// Offsets a cursor can take on row `r`: [first, last].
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
    let text = |a: usize, b: usize| layout.gs[a..b].join("");
    let mut segs: Vec<PromptSeg> = Vec::new();
    if caret < first as isize || caret > last as isize {
        push_seg(&mut segs, text(first, drawn_end));
    } else if (caret as usize) < drawn_end {
        // On a drawn grapheme: invert it. Whitespace (a tab, say) shows as one
        // plain cell so the cursor never changes a row's width.
        let c = caret as usize;
        let g = layout.gs[c];
        push_seg(&mut segs, text(first, c));
        segs.push(PromptSeg {
            text: if is_space(g) {
                " ".to_string()
            } else {
                g.to_string()
            },
            caret: true,
            tone: None,
        });
        push_seg(&mut segs, text(c + 1, drawn_end));
    } else {
        // Past the drawn text (end of line, or hanging whitespace): a solid cell
        // in the column reserved for it.
        push_seg(&mut segs, text(first, drawn_end));
        segs.push(PromptSeg {
            text: " ".to_string(),
            caret: true,
            tone: None,
        });
    }
    segs
}

fn push_seg(segs: &mut Vec<PromptSeg>, text: String) {
    if !text.is_empty() {
        segs.push(PromptSeg::plain(&text));
    }
}

/// The rows to draw for the input box, pre-wrapped to `width` columns.
///
/// The prefix sits on the first row only; continuation rows align under the
/// text. The layout ignores the cursor; the cursor inverts the cell it sits on.
/// More rows than `MAX_PROMPT_ROWS` are windowed so the cursor's row (or, when
/// idle, the last row) stays visible.
pub fn prompt_rows(text: &str, cursor: usize, width: usize, busy: bool) -> Vec<Vec<PromptSeg>> {
    let gs = graphemes(text);
    let cur = cursor.min(gs.len());
    let mut rows: Vec<Vec<PromptSeg>> = Vec::new();
    let mut caret_row: Option<usize> = None;

    for (index, (start, end)) in logical_lines(&gs).into_iter().enumerate() {
        let layout = layout_line(gs[start..end].to_vec(), line_budget(width, index));
        let caret: isize = if !busy && cur >= start && cur <= end {
            (cur - start) as isize
        } else {
            -1
        };
        let caret_off = if caret >= 0 {
            Some(caret as usize)
        } else {
            None
        };
        for r in 0..layout.starts.len() {
            let on_this_row = caret_off.is_some_and(|off| layout.row_of[off] == r);
            if on_this_row {
                caret_row = Some(rows.len());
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
            let drawn = draw_row(&layout, r, if on_this_row { caret } else { -1 });
            let mut row = Vec::with_capacity(drawn.len() + 1);
            row.push(lead);
            row.extend(drawn);
            rows.push(row);
        }
    }

    if rows.len() > MAX_PROMPT_ROWS {
        let focus = caret_row.unwrap_or(rows.len() - 1);
        let start = (focus as isize - (MAX_PROMPT_ROWS as isize - 1))
            .min((rows.len() - MAX_PROMPT_ROWS) as isize)
            .max(0) as usize;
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
/// `width` is the SAME width given to `prompt_rows`, so the rows walked are the
/// rows drawn. `goal` is the column carried over from the previous vertical
/// move; omit it to start from the cursor's own column. Columns are display
/// columns, so an emoji counts 2 and the cursor never lands inside one.
pub fn cursor_vertical(
    state: &PromptState,
    width: usize,
    dir: i32,
    goal: Option<usize>,
) -> Option<VerticalMove> {
    let gs = graphemes(&state.text);
    let cur = state.cursor.min(gs.len());
    let lines = logical_lines(&gs);
    let li = lines.iter().position(|&(s, e)| cur >= s && cur <= e)?;
    let layout_of =
        |i: usize| layout_line(gs[lines[i].0..lines[i].1].to_vec(), line_budget(width, i));

    let here = layout_of(li);
    let off = cur - lines[li].0;
    let row = here.row_of[off];
    let want = goal.unwrap_or(here.col_of[off]);

    let ti: usize;
    let target: LineLayout;
    let target_row: usize;
    if dir < 0 {
        if row > 0 {
            ti = li;
            target = here;
            target_row = row - 1;
        } else if li > 0 {
            ti = li - 1;
            target = layout_of(ti);
            target_row = target.starts.len() - 1;
        } else {
            return None;
        }
    } else if row < here.starts.len() - 1 {
        ti = li;
        target = here;
        target_row = row + 1;
    } else if li < lines.len() - 1 {
        ti = li + 1;
        target = layout_of(ti);
        target_row = 0;
    } else {
        return None;
    }

    // Nearest offset first (↑ walks the row right-to-left, ↓ left-to-right);
    // prefer the rightmost column not past the goal, else — the whole row
    // starts past it, a wide glyph — the leftmost. Ties keep the nearest.
    let (first, last) = row_span(&target, target_row);
    let mut best: Option<(usize, usize)> = None;
    if dir < 0 {
        let mut o = last as isize;
        while o >= first as isize {
            let oo = o as usize;
            let col = target.col_of[oo];
            if is_better(best, col, want) {
                best = Some((oo, col));
            }
            o -= 1;
        }
    } else {
        let mut o = first;
        while o <= last {
            let col = target.col_of[o];
            if is_better(best, col, want) {
                best = Some((o, col));
            }
            o += 1;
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

fn is_better(best: Option<(usize, usize)>, col: usize, want: usize) -> bool {
    match best {
        None => true,
        Some((_, best_col)) => {
            (col <= want && (best_col > want || col > best_col))
                || (col > want && best_col > want && col < best_col)
        }
    }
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

    fn s(text: &str, cursor: usize) -> PromptState {
        PromptState {
            text: text.to_string(),
            cursor,
        }
    }

    /// Walk a move until it stops changing the cursor.
    fn walk(mv: impl Fn(&PromptState) -> PromptState, start: PromptState) -> Vec<usize> {
        let mut seen = vec![start.cursor];
        let mut st = start;
        loop {
            let next = mv(&st);
            if next.cursor == st.cursor {
                return seen;
            }
            st = next;
            seen.push(st.cursor);
        }
    }

    /// Press a delete until the text stops changing; return each text seen.
    fn press(del: impl Fn(&PromptState) -> PromptState, start: PromptState) -> Vec<String> {
        let mut seen = vec![start.text.clone()];
        let mut st = start;
        loop {
            let next = del(&st);
            if next.text == st.text {
                return seen;
            }
            st = next;
            seen.push(st.text.clone());
        }
    }

    /// The drawn text of every row with the prefix and cursor cell stripped.
    fn plain(rows: &[Vec<PromptSeg>]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row[1..]
                    .iter()
                    .map(|seg| {
                        if seg.caret {
                            format!("\u{0}{}", seg.text)
                        } else {
                            seg.text.clone()
                        }
                    })
                    .collect::<String>()
            })
            .collect()
    }

    /// Row index and display column (after the 2-col prefix) of the drawn caret.
    fn drawn(state: &PromptState, width: usize) -> (usize, usize) {
        let rows = prompt_rows(&state.text, state.cursor, width, false);
        for (r, row) in rows.iter().enumerate() {
            let mut col = 0usize;
            for seg in &row[1..] {
                if seg.caret {
                    return (r, col);
                }
                col += text_width(&seg.text);
            }
        }
        panic!("no caret drawn");
    }

    fn row_width(row: &[PromptSeg]) -> usize {
        row.iter().map(|seg| text_width(&seg.text)).sum()
    }

    // ------------------------------------------------ cursor ops

    #[test]
    fn inserts_at_the_cursor_not_just_the_end() {
        let st = insert_at_cursor(&s("helo", 3), "l");
        assert_eq!(st.text, "hello");
        assert_eq!(st.cursor, 4);
    }

    #[test]
    fn backspace_deletes_before_the_cursor_only() {
        let st = backspace_at_cursor(&s("hello", 3));
        assert_eq!(st.text, "helo");
        assert_eq!(st.cursor, 2);
        let start = backspace_at_cursor(&s("hello", 0));
        assert_eq!(start, s("hello", 0));
    }

    #[test]
    fn forward_delete_removes_the_grapheme_at_the_cursor() {
        let st = delete_at_cursor(&s("hello", 1));
        assert_eq!(st.text, "hllo");
        assert_eq!(st.cursor, 1);
        assert_eq!(delete_at_cursor(&s("hello", 5)), s("hello", 5));
    }

    #[test]
    fn left_and_right_clamp_at_the_edges() {
        assert_eq!(cursor_left(&s("ab", 0)).cursor, 0);
        assert_eq!(cursor_right(&s("ab", 2)).cursor, 2);
        assert_eq!(cursor_left(&s("ab", 2)).cursor, 1);
        assert_eq!(cursor_right(&s("ab", 0)).cursor, 1);
    }

    #[test]
    fn cursor_is_a_grapheme_index() {
        // "🎉x" — the emoji is 2 UTF-16 units but ONE grapheme.
        let st = prompt_state("🎉x");
        assert_eq!(st.cursor, 2);
        assert_eq!(cursor_left(&st).cursor, 1);
        assert_eq!(backspace_at_cursor(&s("🎉x", 1)).text, "x");
        // an emoji or ZWJ family is one step
        assert_eq!(walk(cursor_right, s("a👨‍👩‍👧b", 0)), vec![0, 1, 2, 3]);
    }

    #[test]
    fn inserting_an_emoji_lands_the_cursor_past_it_whole() {
        let st = insert_at_cursor(&prompt_state(""), "🎉x");
        assert_eq!(st.text, "🎉x");
        assert_eq!(st.cursor, 2);
        let more = insert_at_cursor(&st, "!");
        assert_eq!(more.text, "🎉x!");
        assert_eq!(more.cursor, 3);
    }

    #[test]
    fn newlines_are_characters_and_home_end() {
        let st = insert_at_cursor(&prompt_state("ab"), "\nc");
        assert_eq!(st.text, "ab\nc");
        assert_eq!(st.cursor, 4);
        assert_eq!(cursor_home(&prompt_state("abc")).cursor, 0);
        assert_eq!(cursor_end(&prompt_state("abc")).cursor, 3);
    }

    // ------------------------------------------------ rendering

    const W: usize = 20;

    #[test]
    fn empty_box_draws_the_prefix_and_caret() {
        let rows = prompt_rows("", 0, W, false);
        assert_eq!(rows.len(), 1);
        let flat: String = rows[0].iter().map(|s| s.text.as_str()).collect();
        assert!(flat.contains('›'));
        assert!(rows[0].iter().any(|s| s.caret));
        assert_eq!(rows[0][0].tone, Some(Tone::Accent));
    }

    #[test]
    fn prefix_on_the_first_row_only_and_continuation_rows_indent() {
        let text = "aaaa bbbb cccc dddd eeee ffff gggg";
        let rows = prompt_rows(text, grapheme_count(text), W, false);
        assert!(rows.len() > 1);
        assert_eq!(rows[0][0].text, "› ");
        assert_eq!(rows[1][0].text, "  ");
        assert_eq!(rows[1][0].tone, None);
    }

    #[test]
    fn no_row_exceeds_the_width_budget() {
        let text = format!(
            "{}🎉🎉🎉 supercalifragilisticexpialidocious",
            "word ".repeat(40)
        );
        let rows = prompt_rows(&text, grapheme_count(&text), W, false);
        for row in &rows {
            assert!(!row.is_empty());
            assert!(row_width(row) <= W);
        }
        assert_eq!(rows.len(), MAX_PROMPT_ROWS);
    }

    #[test]
    fn the_last_column_is_reserved_for_the_cursor_cell_past_the_text() {
        // 18 columns after the 2-col prefix at width 20: 17 for text + 1 cursor.
        let text = "x".repeat(17);
        let rows = prompt_rows(&text, text.chars().count(), W, false);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].iter().any(|s| s.caret));
        // an 18th char wraps — wherever the cursor is.
        let longer = format!("{}x", text);
        assert_eq!(prompt_rows(&longer, 0, W, false).len(), 2);
        let rows2 = prompt_rows(&longer, 18, W, false);
        assert_eq!(rows2.len(), 2);
        assert!(rows2[1].iter().any(|s| s.caret));
    }

    #[test]
    fn caret_renders_mid_text_when_the_cursor_moves_left() {
        let rows = prompt_rows("hello", 2, W, false);
        let flat: Vec<&PromptSeg> = rows.iter().flatten().collect();
        let idx = flat.iter().position(|s| s.caret).unwrap();
        let before: String = flat[..idx].iter().map(|s| s.text.as_str()).collect();
        assert!(before.contains("he"));
        assert!(!before.contains("llo"));
    }

    #[test]
    fn multi_line_input_caret_after_a_newline_opens_a_new_row() {
        let rows = prompt_rows("ab\ncd", 5, W, false);
        let last = rows.last().unwrap();
        assert!(last.iter().any(|s| s.caret));
        let joined: String = last.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("cd"));
    }

    #[test]
    fn windowing_follows_the_cursor() {
        let text = (0..20)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let at_start = prompt_rows(&text, 0, W, false);
        assert!(at_start[0].iter().any(|s| s.caret));
        let at_end = prompt_rows(&text, grapheme_count(&text), W, false);
        assert!(at_end.last().unwrap().iter().any(|s| s.caret));
        assert_eq!(at_end.len(), MAX_PROMPT_ROWS);
    }

    #[test]
    fn busy_hides_the_caret_but_keeps_the_rows() {
        let rows = prompt_rows("hello", 2, W, true);
        assert!(!rows.iter().flatten().any(|s| s.caret));
    }

    // ------------------------------------------------ emacs moves

    #[test]
    fn word_moves_land_on_word_edges_and_cross_lines() {
        let t = "hello, big  world";
        assert_eq!(walk(cursor_word_right, s(t, 0)), vec![0, 5, 10, 17]);
        assert_eq!(walk(cursor_word_left, s(t, 17)), vec![17, 12, 7, 0]);
        assert_eq!(cursor_word_right(&s(t, 2)).cursor, 5);
        assert_eq!(cursor_word_left(&s(t, 9)).cursor, 7);
        let ml = "one\n\n  two";
        assert_eq!(cursor_word_right(&s(ml, 3)).cursor, 10);
        assert_eq!(cursor_word_left(&s(ml, 7)).cursor, 0);
        assert_eq!(cursor_word_right(&s("café🎉naïve2", 0)).cursor, 4);
        assert_eq!(cursor_word_right(&s("café🎉naïve2", 4)).cursor, 11);
        assert_eq!(cursor_word_right(&s("  ,, ", 0)).cursor, 5);
        assert_eq!(cursor_word_left(&s("  ,, ", 5)).cursor, 0);
        assert_eq!(cursor_word_right(&s("", 0)).cursor, 0);
    }

    #[test]
    fn line_moves_double_press_to_the_whole_input() {
        let t = "first\nsecond line\nthird";
        assert_eq!(cursor_line_start(&s(t, 10)).cursor, 6);
        let once = cursor_line_start(&s(t, 10));
        assert_eq!(cursor_line_start(&once).cursor, 0);
        let once = cursor_line_end(&s(t, 8));
        assert_eq!(once.cursor, 17);
        assert_eq!(cursor_line_end(&once).cursor, grapheme_count(t));
        assert_eq!(cursor_line_start(&s(t, 3)).cursor, 0);
        assert_eq!(cursor_line_start(&s(t, 0)).cursor, 0);
        assert_eq!(cursor_line_end(&s(t, 20)).cursor, grapheme_count(t));
        let e = "ab\n\ncd";
        assert_eq!(cursor_line_start(&s(e, 3)).cursor, 0);
        assert_eq!(cursor_line_end(&s(e, 3)).cursor, 6);
        let w = "x\n🎉👨‍👩‍👧y";
        assert_eq!(cursor_line_end(&s(w, 2)).cursor, 5);
        assert_eq!(cursor_line_start(&s(w, 5)).cursor, 2);
    }

    #[test]
    fn word_deletes_mirror_their_moves() {
        let t = "hello, big  world";
        assert_eq!(
            press(delete_word_left, s(t, 17)),
            vec!["hello, big  world", "hello, big  ", "hello, ", ""]
        );
        assert_eq!(delete_word_left(&s("hello world", 8)), s("hello rld", 6));
        assert_eq!(
            press(delete_word_right, s(t, 0)),
            vec!["hello, big  world", ", big  world", "  world", ""]
        );
        assert_eq!(delete_word_right(&s("hello world", 2)), s("he world", 2));
    }

    #[test]
    fn ctrl_w_deletes_back_to_the_previous_whitespace() {
        assert_eq!(
            delete_whitespace_word_left(&s("cat ~/a/b.txt  ", 15)),
            s("cat ", 4)
        );
        assert_eq!(
            delete_whitespace_word_left(&s("see https://x.io/a?b=c", 22)),
            s("see ", 4)
        );
        assert_eq!(delete_word_left(&s("foo-bar baz", 7)), s("foo- baz", 4));
        assert_eq!(
            delete_whitespace_word_left(&s("foo-bar baz", 7)),
            s(" baz", 0)
        );
    }

    #[test]
    fn ctrl_u_deletes_to_the_line_start_then_everything() {
        let ml = "one\ntwo three";
        assert_eq!(
            press(delete_to_line_start, s(ml, ml.chars().count())),
            vec!["one\ntwo three", "one\n", ""]
        );
        assert_eq!(delete_to_line_start(&s("one\ntwo", 6)), s("one\no", 4));
        assert_eq!(delete_to_line_start(&s("one\no", 4)), s("o", 0));
        assert_eq!(delete_word_left(&s("one\ntwo", 4)), s("two", 0));
        assert_eq!(delete_word_right(&s("one\ntwo", 3)), s("one", 3));
        assert_eq!(delete_whitespace_word_left(&s("one\n", 4)), s("", 0));
    }

    #[test]
    fn deletes_never_split_a_grapheme_and_noop_at_the_edge() {
        let accent = "café";
        assert_eq!(grapheme_count(accent), 4);
        assert_eq!(delete_word_left(&s(accent, 4)), s("", 0));
        assert_eq!(delete_whitespace_word_left(&s("a 👨‍👩‍👧", 3)), s("a ", 2));
        assert_eq!(delete_to_line_start(&s("👨‍👩‍👧x", 1)), s("x", 0));
        assert_eq!(delete_word_left(&s("abc", 0)), s("abc", 0));
        assert_eq!(delete_whitespace_word_left(&s("abc", 0)), s("abc", 0));
        assert_eq!(delete_to_line_start(&s("abc", 0)), s("abc", 0));
        assert_eq!(delete_word_right(&s("abc", 3)), s("abc", 3));
        assert_eq!(delete_word_left(&s("", 0)), s("", 0));
    }

    #[test]
    fn a_delete_removes_exactly_the_span_its_move_covers_at_every_position() {
        let t = "hello, big  world";
        let texts = [
            t,
            "one\n\n  two",
            "café🎉naïve2",
            "  ,, ",
            "x\n🎉👨‍👩‍👧y",
            "a-b c\td",
        ];
        for text in texts {
            let g = graphemes(text);
            for c in 0..=g.len() {
                let st = s(text, c);
                let back = |del: &dyn Fn(&PromptState) -> PromptState, to: usize| {
                    let r = del(&st);
                    assert_eq!(r.cursor, to);
                    let expect = format!("{}{}", g[..to].join(""), g[c..].join(""));
                    assert_eq!(r.text, expect);
                };
                back(&delete_word_left, cursor_word_left(&st).cursor);
                back(&delete_to_line_start, cursor_line_start(&st).cursor);
                // ^w has no move of its own: it drops a run of non-space then
                // the spaces after it, and stops at a space or the start.
                let w = delete_whitespace_word_left(&st);
                assert_eq!(
                    w.text,
                    format!("{}{}", g[..w.cursor].join(""), g[c..].join(""))
                );
                let dropped = g[w.cursor..c].join("");
                assert!(non_space_then_space(&dropped), "dropped {dropped:?}");
                if w.cursor > 0 {
                    assert!(is_space(g[w.cursor - 1]));
                }
                if c > 0 {
                    assert!(w.cursor < c);
                }
                let fwd = delete_word_right(&st);
                assert_eq!(fwd.cursor, c);
                assert_eq!(
                    fwd.text,
                    format!(
                        "{}{}",
                        g[..c].join(""),
                        g[cursor_word_right(&st).cursor..].join("")
                    )
                );
            }
        }
    }

    fn is_space_char(c: char) -> bool {
        super::super::markdown::js_space(c)
    }

    /// `/^\S*\s*$/`: a run of non-space then a run of space.
    fn non_space_then_space(text: &str) -> bool {
        let mut in_space = false;
        for c in text.chars() {
            if is_space_char(c) {
                in_space = true;
            } else if in_space {
                return false;
            }
        }
        true
    }

    // ------------------------------------------------ inverse-video cursor

    #[test]
    fn inverts_the_grapheme_it_sits_on_adding_no_column() {
        let rows = prompt_rows("hello", 1, 40, false);
        let caret = rows[0].iter().find(|s| s.caret).unwrap();
        assert_eq!(caret.text, "e");
        let drawn: String = rows[0][1..].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(drawn, "hello");
    }

    #[test]
    fn at_the_end_of_a_line_it_is_a_solid_cell() {
        let rows = prompt_rows("ab\ncd", 2, 40, false);
        let last = rows[0].last().unwrap();
        assert_eq!(
            last,
            &PromptSeg {
                text: " ".to_string(),
                caret: true,
                tone: None
            }
        );
    }

    #[test]
    fn inverts_a_wide_glyph_whole() {
        let rows = prompt_rows("a🎉b", 1, 40, false);
        let caret = rows[0].iter().find(|s| s.caret).unwrap();
        assert_eq!(caret.text, "🎉");
    }

    #[test]
    fn moving_the_cursor_never_shifts_or_rewraps_the_text() {
        let samples = [
            "aaaa bbbb cccc dddd eeee",
            "🎉🎉 wide 🎉 glyphs 🎉🎉\nand\n\nmore",
            "a  b   c    d     e      f",
            "supercalifragilisticexpialidocious word",
        ];
        let mut checked = 0;
        for text in samples {
            for width in [10usize, 14, 23] {
                // Busy = no cursor at all: the reference layout.
                let ref_rows = plain(&prompt_rows(text, 0, width, true));
                if ref_rows.len() >= MAX_PROMPT_ROWS {
                    continue; // windowed: rows differ by design
                }
                checked += 1;
                for c in 0..=grapheme_count(text) {
                    let rows = prompt_rows(text, c, width, false);
                    assert_eq!(rows.len(), ref_rows.len());
                    for row in &rows {
                        assert!(row_width(row) <= width);
                    }
                    for (r, drawn) in plain(&rows).into_iter().enumerate() {
                        let ref_row = &ref_rows[r];
                        let Some(at) = drawn.find('\u{0}') else {
                            assert_eq!(&drawn, ref_row);
                            continue;
                        };
                        let before = &drawn[..at];
                        let after = &drawn[at + 1..];
                        assert!(
                            ref_row.starts_with(before),
                            "ref {ref_row:?} drawn {drawn:?}"
                        );
                        let tail = &ref_row[before.len()..];
                        let ok = tail == after
                            || (tail.is_empty() && after == " ")
                            || tail.chars().next().map(is_space_char).unwrap_or(false);
                        assert!(ok, "ref {ref_row:?} drawn {drawn:?}");
                    }
                }
            }
        }
        assert!(checked > 6);
    }

    #[test]
    fn leading_spaces_on_the_first_row_are_drawn() {
        let rows = prompt_rows("  indented", 0, 40, false);
        let caret = rows[0].iter().find(|s| s.caret).unwrap();
        assert_eq!(caret.text, " ");
        let body: String = rows[0][1..].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(body, "  indented");
    }

    // ------------------------------------------------ vertical moves

    #[test]
    fn up_down_across_logical_lines() {
        assert_eq!(
            cursor_up(&s("hello\nworld", 9), 40, None)
                .unwrap()
                .state
                .cursor,
            3
        );
        assert_eq!(
            cursor_down(&s("hello\nworld", 2), 40, None)
                .unwrap()
                .state
                .cursor,
            8
        );
        assert!(cursor_up(&s("hello\nworld", 3), 40, None).is_none());
        assert!(cursor_down(&s("hello\nworld", 8), 40, None).is_none());
        assert!(cursor_up(&s("hi", 1), 40, None).is_none());
        assert!(cursor_down(&s("hi", 1), 40, None).is_none());
        assert!(cursor_up(&s("", 0), 40, None).is_none());
        assert!(cursor_down(&s("", 0), 40, None).is_none());
        assert_eq!(
            cursor_up(&s("ab\nabcdef", 8), 40, None)
                .unwrap()
                .state
                .cursor,
            2
        );
    }

    #[test]
    fn empty_lines_step_on_and_off() {
        let text = "abc\n\nxyz";
        let on_empty = cursor_down(&s(text, 2), 40, None).unwrap();
        assert_eq!(on_empty.state.cursor, 4);
        let below = cursor_down(&on_empty.state, 40, Some(on_empty.goal)).unwrap();
        assert_eq!(below.state.cursor, 7);
        let m = cursor_down(&s("abc\n", 1), 40, None).unwrap();
        assert_eq!(m.state.cursor, 4);
        assert!(cursor_down(&m.state, 40, None).is_none());
    }

    #[test]
    fn goal_column_kept_across_a_short_line() {
        let text = "abcdefgh\nab\nabcdefgh";
        let up1 = cursor_up(&s(text, 9 + 3 + 6), 40, None).unwrap();
        assert_eq!(up1.state.cursor, 11);
        assert_eq!(up1.goal, 6);
        let up2 = cursor_up(&up1.state, 40, Some(up1.goal)).unwrap();
        assert_eq!(up2.state.cursor, 6);
        let up1 = cursor_up(&s("abcdefgh\nab\nabcdefgh", 18), 40, None).unwrap();
        let up2 = cursor_up(&up1.state, 40, None).unwrap();
        assert_eq!(up2.state.cursor, 2);
    }

    #[test]
    fn wrapped_rows_are_visual_rows() {
        const BW: usize = 12; // 10 text columns per row
        let para = "aaaa bbbb cccc dddd eeee";
        assert!(prompt_rows(para, 0, BW, false).len() > 1);
        let down = cursor_down(&s(para, 0), BW, None).unwrap();
        assert_eq!(drawn(&down.state, BW).0, 1);
        assert_eq!(drawn(&down.state, BW).1, 0);
        let back = cursor_up(&down.state, BW, Some(down.goal)).unwrap();
        assert_eq!(back.state.cursor, 0);

        let rows = prompt_rows(para, para.chars().count(), BW, false).len();
        let mut state = s(para, 2);
        let mut goal: Option<usize> = None;
        let mut seen = vec![drawn(&state, BW).0];
        while let Some(m) = cursor_down(&state, BW, goal) {
            state = m.state;
            goal = Some(m.goal);
            seen.push(drawn(&state, BW).0);
        }
        assert_eq!(seen, (0..rows).collect::<Vec<_>>());
        for i in (1..rows).rev() {
            let m = cursor_up(&state, BW, goal).unwrap();
            state = m.state;
            goal = Some(m.goal);
            assert_eq!(drawn(&state, BW).0, i - 1);
        }
        assert!(cursor_up(&state, BW, goal).is_none());

        let at = s(para, 2); // "aa|aa", col 2
        let m = cursor_down(&at, BW, None).unwrap();
        assert_eq!(drawn(&m.state, BW).1, 2);

        let text = format!("{}\nxyz", para);
        let last_row = prompt_rows(para, para.chars().count(), BW, false).len() - 1;
        let on_last = s(&text, para.len() - 2);
        assert_eq!(drawn(&on_last, BW).0, last_row);
        let m = cursor_down(&on_last, BW, None).unwrap();
        assert_eq!(drawn(&m.state, BW).0, last_row + 1);
        let back = cursor_up(&m.state, BW, Some(m.goal)).unwrap();
        assert_eq!(drawn(&back.state, BW).0, last_row);
    }

    #[test]
    fn multi_byte_graphemes_are_one_step_and_two_columns() {
        let m = cursor_up(&s("🎉🎉🎉\nabcd", 8), 40, None).unwrap();
        assert_eq!(m.state.cursor, 2);
        let m = cursor_up(&s("🎉🎉🎉\nabc", 7), 40, None).unwrap();
        assert_eq!(m.state.cursor, 1);
        // A ZWJ family is ONE grapheme here, but markdown::text_width charges
        // its parts (2 + 0 + 2, the documented divergence from string-width),
        // so a goal of 4 has no slot on its row past the family: it lands
        // before it.
        let family = "👨‍👩‍👧";
        assert_eq!(grapheme_count(&format!("{}x", family)), 2);
        let text = format!("{}x\nabcd", family);
        let m = cursor_up(&s(&text, 7), 40, None).unwrap();
        assert_eq!(m.goal, 4);
        assert_eq!(m.state.cursor, 0);
        let down = cursor_down(&m.state, 40, Some(m.goal)).unwrap();
        assert_eq!(down.state.cursor, 7);
    }

    // ------------------------------------------------ oracle

    fn layout_all(text: &str, width: usize) -> Vec<(usize, usize, usize)> {
        let n = grapheme_count(text);
        (0..=n)
            .map(|c| {
                let st = s(text, c);
                let (row, col) = drawn(&st, width);
                (row, col, prompt_rows(text, c, width, false).len())
            })
            .collect()
    }

    fn oracle(all: &[(usize, usize, usize)], cursor: usize, dir: i32) -> Option<usize> {
        let here = all[cursor];
        let target = here.0 as isize + dir as isize;
        if target < 0 || target >= here.2 as isize {
            return None;
        }
        let target = target as usize;
        let mut best: Option<(usize, usize)> = None;
        let mut order: Vec<usize> = (0..all.len()).collect();
        order.sort_by_key(|&c| ((c as isize - cursor as isize).abs(), c));
        for c in order {
            let d = all[c];
            if d.0 != target {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, best_col)) => {
                    (d.1 <= here.1 && (best_col > here.1 || d.1 > best_col))
                        || (d.1 > here.1 && best_col > here.1 && d.1 < best_col)
                }
            };
            if better {
                best = Some((c, d.1));
            }
        }
        best.map(|(c, _)| c)
    }

    fn check_all(text: &str, width: usize) -> bool {
        let all = layout_all(text, width);
        // `drawn` reads the WINDOWED rows; fewer rows than the cap at every
        // cursor position means nothing is ever cut, so the oracle is sound.
        if all.iter().any(|d| d.2 >= MAX_PROMPT_ROWS) {
            return false;
        }
        for c in 0..all.len() {
            for dir in [-1i32, 1] {
                let got = if dir < 0 {
                    cursor_up(&s(text, c), width, None)
                } else {
                    cursor_down(&s(text, c), width, None)
                }
                .map(|m| m.state.cursor);
                assert_eq!(
                    got,
                    oracle(&all, c, dir),
                    "text {text:?} width {width} cursor {c} dir {dir}"
                );
            }
        }
        true
    }

    #[test]
    fn up_down_agree_with_an_exhaustive_search_over_drawn_carets() {
        let samples = [
            "aaaa bbbb cccc dddd eeee",
            "x\n\nlonger line that wraps\nend",
            "🎉🎉 wide 🎉 glyphs 🎉🎉🎉 wrap too",
            "supercalifragilisticexpialidocious word",
            "a  b   c    d     e      f",
        ];
        for text in samples {
            for width in [14usize, 17, 23] {
                assert!(check_all(text, width), "{text:?} @{width} skipped");
            }
        }
    }

    #[test]
    fn seeded_random_texts_match_the_oracle() {
        let mut seed: u64 = 667;
        let rnd = |seed: &mut u64, n: usize| -> usize {
            *seed = (*seed * 1103515245 + 12345) % 2147483648;
            (*seed % n as u64) as usize
        };
        let atoms = [
            "a",
            "bb",
            "ccc",
            "dddd",
            "supercalifragilistic",
            "🎉",
            "é",
            "👨‍👩‍👧",
            " ",
            "  ",
            "   ",
            "\n",
        ];
        let mut checked = 0;
        for _ in 0..300 {
            let width = 9 + rnd(&mut seed, 14);
            let mut text = String::new();
            let parts = 1 + rnd(&mut seed, 12);
            for _ in 0..parts {
                text.push_str(atoms[rnd(&mut seed, atoms.len())]);
            }
            if !check_all(&text, width) {
                continue;
            }
            checked += 1;
        }
        assert!(checked > 150);
    }
}
