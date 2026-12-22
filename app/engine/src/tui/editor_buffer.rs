//! The editing core of the file editor, as a pure reducer
//! (`src/tui/editorBuffer.ts`).
//!
//! The identity files are multi-kilobyte markdown, and the external `$EDITOR`
//! handover was where the cross-platform flakiness lived. The editor is a
//! native screen and all of its actual behaviour lives here: no terminal, no
//! I/O, text in and next state out.
//!
//! Paste shares one rule with the rest of the app: a chunk is whatever the
//! terminal delivered — a keystroke, a bracketed paste, a batch of both — and
//! newlines inside it are CHARACTERS, never submit signals. There is no submit
//! here, so a chunk is simply inserted, newlines and all.
//!
//! Columns are Unicode scalar values (`char`s) rather than the TS module's
//! UTF-16 code units, matching the rest of the Rust TUI (`layout`, `canvas`).
//! They differ only around astral characters (an emoji counts 1 here, 2 in
//! JS); the reducer is exhaustive over them all the same.

/// The buffer's editing state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorBuffer {
    pub lines: Vec<String>,
    /// Cursor row, 0-based, always a valid index into `lines`.
    pub row: usize,
    /// Cursor column, 0-based, always ≤ the current line's length.
    pub col: usize,
    /// The column the cursor is TRYING to hold when moving vertically across
    /// shorter lines — the standard goal-column behaviour of every editor.
    pub goal: usize,
}

/// Which key a motion was mapped from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorMoveKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

/// The subset of an Ink key event the editor cares about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditorKey {
    pub up_arrow: bool,
    pub down_arrow: bool,
    pub left_arrow: bool,
    pub right_arrow: bool,
    pub home: bool,
    pub end: bool,
    pub page_up: bool,
    pub page_down: bool,
}

/// One rendered row of the editor viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorRow {
    /// Pre-sliced to the column budget.
    pub text: String,
    pub is_cursor_row: bool,
}

/// What the screen should draw: the window and its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorViewport {
    /// First buffer row on screen.
    pub first_row: usize,
    /// First rendered column of every row.
    pub first_col: usize,
    /// At most `rows` entries.
    pub rows: Vec<EditorRow>,
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn drop_chars(s: &str, n: usize) -> String {
    s.chars().skip(n).collect()
}

/// CRLF / CR → LF and tabs → two spaces. Tabs become two spaces on load AND on
/// input alike: markdown does not want literal tabs, and a tab character's
/// width is whatever the terminal feels like today.
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' => out.push_str("  "),
            _ => out.push(c),
        }
    }
    out
}

pub fn editor_from_text(text: &str) -> EditorBuffer {
    let lines: Vec<String> = normalize(text).split('\n').map(|l| l.to_string()).collect();
    EditorBuffer {
        lines,
        row: 0,
        col: 0,
        goal: 0,
    }
}

pub fn editor_text(buf: &EditorBuffer) -> String {
    buf.lines.join("\n")
}

/// Build the next buffer state from the (already mutated) `lines`.
fn at(lines: Vec<String>, row: usize, col: usize) -> EditorBuffer {
    let len = lines.get(row).map(|l| char_len(l)).unwrap_or(0);
    let c = col.min(len);
    EditorBuffer {
        lines,
        row,
        col: c,
        goal: c,
    }
}

/// A VERTICAL move: `col` follows the goal column, clamped to the line, but the
/// goal itself is kept — crossing a shorter line must not shrink it, so moving
/// back out lands where you were heading, like every real editor.
fn vmove(buf: &EditorBuffer, row: usize) -> EditorBuffer {
    let len = buf.lines.get(row).map(|l| char_len(l)).unwrap_or(0);
    EditorBuffer {
        lines: buf.lines.clone(),
        row,
        col: buf.goal.min(len),
        goal: buf.goal,
    }
}

/// Insert a chunk of text at the cursor — a keystroke, a paste, or anything in
/// between.
pub fn editor_insert(buf: &EditorBuffer, chunk: &str) -> EditorBuffer {
    let normalized = normalize(chunk);
    if normalized.is_empty() {
        return buf.clone();
    }
    let parts: Vec<&str> = normalized.split('\n').collect();
    let mut lines = buf.lines.clone();
    let line = lines.get(buf.row).cloned().unwrap_or_default();
    let before = take_chars(&line, buf.col);
    let after = drop_chars(&line, buf.col);
    if parts.len() == 1 {
        lines[buf.row] = format!("{before}{normalized}{after}");
        let col = buf.col + char_len(&normalized);
        return at(lines, buf.row, col);
    }
    let mut replacement: Vec<String> = Vec::with_capacity(parts.len());
    replacement.push(format!("{}{}", before, parts[0]));
    for p in &parts[1..parts.len() - 1] {
        replacement.push((*p).to_string());
    }
    let last = parts[parts.len() - 1];
    replacement.push(format!("{last}{after}"));
    let inserted = replacement.len();
    lines.splice(buf.row..buf.row + 1, replacement);
    at(lines, buf.row + inserted - 1, char_len(last))
}

pub fn editor_insert_newline(buf: &EditorBuffer) -> EditorBuffer {
    editor_insert(buf, "\n")
}

pub fn editor_backspace(buf: &EditorBuffer) -> EditorBuffer {
    if buf.row == 0 && buf.col == 0 {
        return buf.clone();
    }
    let mut lines = buf.lines.clone();
    if buf.col == 0 {
        // Join with the previous line, landing at the seam.
        let prev = lines[buf.row - 1].clone();
        let seam = char_len(&prev);
        lines[buf.row - 1] = format!("{prev}{}", lines[buf.row]);
        lines.remove(buf.row);
        return at(lines, buf.row - 1, seam);
    }
    let line = lines[buf.row].clone();
    lines[buf.row] = format!(
        "{}{}",
        take_chars(&line, buf.col - 1),
        drop_chars(&line, buf.col)
    );
    at(lines, buf.row, buf.col - 1)
}

pub fn editor_delete(buf: &EditorBuffer) -> EditorBuffer {
    let line = buf.lines[buf.row].clone();
    if buf.col < char_len(&line) {
        let mut lines = buf.lines.clone();
        lines[buf.row] = format!(
            "{}{}",
            take_chars(&line, buf.col),
            drop_chars(&line, buf.col + 1)
        );
        return at(lines, buf.row, buf.col);
    }
    if buf.row == buf.lines.len() - 1 {
        return buf.clone();
    }
    let mut lines = buf.lines.clone();
    lines[buf.row] = format!("{line}{}", lines[buf.row + 1]);
    lines.remove(buf.row + 1);
    at(lines, buf.row, buf.col)
}

/// Map an Ink key event onto a move, so the screen stays a thin shell and the
/// reducer stays testable without a terminal.
pub fn editor_apply_keys(key: &EditorKey) -> Option<EditorMoveKey> {
    if key.left_arrow {
        return Some(EditorMoveKey::Left);
    }
    if key.right_arrow {
        return Some(EditorMoveKey::Right);
    }
    if key.up_arrow {
        return Some(EditorMoveKey::Up);
    }
    if key.down_arrow {
        return Some(EditorMoveKey::Down);
    }
    if key.home {
        return Some(EditorMoveKey::Home);
    }
    if key.end {
        return Some(EditorMoveKey::End);
    }
    if key.page_up {
        return Some(EditorMoveKey::PageUp);
    }
    if key.page_down {
        return Some(EditorMoveKey::PageDown);
    }
    None
}

pub fn editor_move(buf: &EditorBuffer, key: EditorMoveKey, page_rows: i64) -> EditorBuffer {
    let last = buf.lines.len() - 1;
    match key {
        EditorMoveKey::Left => {
            if buf.row == 0 && buf.col == 0 {
                return buf.clone();
            }
            if buf.col > 0 {
                return at(buf.lines.clone(), buf.row, buf.col - 1);
            }
            let prev = buf.lines[buf.row - 1].clone();
            at(buf.lines.clone(), buf.row - 1, char_len(&prev))
        }
        EditorMoveKey::Right => {
            if buf.col < char_len(&buf.lines[buf.row]) {
                return at(buf.lines.clone(), buf.row, buf.col + 1);
            }
            if buf.row < last {
                return at(buf.lines.clone(), buf.row + 1, 0);
            }
            buf.clone()
        }
        EditorMoveKey::Up => {
            if buf.row == 0 {
                return vmove(buf, 0);
            }
            vmove(buf, buf.row - 1)
        }
        EditorMoveKey::Down => {
            if buf.row == last {
                return vmove(buf, last);
            }
            vmove(buf, buf.row + 1)
        }
        EditorMoveKey::Home => at(buf.lines.clone(), buf.row, 0),
        EditorMoveKey::End => {
            let len = char_len(&buf.lines[buf.row]);
            at(buf.lines.clone(), buf.row, len)
        }
        EditorMoveKey::PageUp => {
            let row = (buf.row as i64 - page_rows).max(0) as usize;
            vmove(buf, row.min(last))
        }
        EditorMoveKey::PageDown => {
            let row = (buf.row as i64)
                .saturating_add(page_rows)
                .clamp(0, last as i64) as usize;
            vmove(buf, row)
        }
    }
}

/// Whether the buffer differs from the file it was loaded from.
///
/// The original is run through the SAME normalisation the loader applies
/// (CRLF/CR → LF, tabs → two spaces), so a file the user only looked at — one
/// with tabs or Windows line endings — is not "dirty" with zero keystrokes,
/// and a bare save does not silently rewrite every line ending.
pub fn editor_is_dirty(buf: &EditorBuffer, original: &str) -> bool {
    let baseline = normalize(original)
        .split('\n')
        .collect::<Vec<&str>>()
        .join("\n");
    editor_text(buf) != baseline
}

/// The first row/column of a window that keeps `cursor` on screen.
///
/// Edge-following, like every editor: the window only moves when the cursor
/// would leave it, so typing near the top does not drag the view around.
pub fn clamp_view(cursor: usize, first: usize, rows: usize) -> usize {
    if cursor < first {
        return cursor;
    }
    if cursor >= first.saturating_add(rows) {
        return cursor - rows + 1;
    }
    first
}

/// The rows of the buffer to render, cursor kept on screen.
pub fn editor_viewport(
    buf: &EditorBuffer,
    first_row: usize,
    first_col: usize,
    rows: usize,
    cols: usize,
) -> EditorViewport {
    // The stored window is clamped against the CURRENT cursor, so a stale
    // window can never leave the cursor off screen.
    let first = clamp_view(buf.row, first_row, rows);
    let col = clamp_view(buf.col, first_col, cols);
    let mut out = Vec::new();
    let limit = buf.lines.len().min(first.saturating_add(rows));
    for r in first..limit {
        let text = take_chars(&drop_chars(&buf.lines[r], col), cols);
        out.push(EditorRow {
            text,
            is_cursor_row: r == buf.row,
        });
    }
    EditorViewport {
        first_row: first,
        first_col: col,
        rows: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(buf: &EditorBuffer) -> String {
        editor_text(buf)
    }

    #[test]
    fn an_empty_file_is_one_empty_line_not_zero() {
        let b = editor_from_text("");
        assert_eq!(b.lines, vec![String::new()]);
    }

    #[test]
    fn crlf_and_tabs_are_normalised_on_load() {
        let b = editor_from_text("a\r\nb\tc");
        assert_eq!(b.lines, vec!["a".to_string(), "b  c".to_string()]);
    }

    #[test]
    fn typing_inserts_at_the_cursor() {
        let b = editor_insert(&editor_from_text("hello"), "X");
        assert_eq!(text_of(&b), "Xhello");
        assert_eq!(b.col, 1);
    }

    #[test]
    fn a_pasted_chunk_with_newlines_is_characters_not_commands() {
        let b = editor_insert(&editor_from_text("ab"), "tok\r\nen1\nmore");
        assert_eq!(text_of(&b), "tok\nen1\nmoreab");
        assert_eq!(b.row, 2);
    }

    #[test]
    fn newline_splits_at_the_cursor() {
        let moved = editor_move(&editor_from_text("abcd"), EditorMoveKey::Right, 10);
        let b = editor_insert_newline(&moved);
        assert_eq!(text_of(&b), "a\nbcd");
        assert_eq!(b.row, 1);
        assert_eq!(b.col, 0);
    }

    #[test]
    fn backspace_at_the_seam_joins_with_the_previous_line() {
        let mut b = editor_from_text("ab\ncd");
        b = editor_move(&b, EditorMoveKey::Down, 10);
        b = editor_backspace(&b);
        assert_eq!(text_of(&b), "abcd");
        assert_eq!(b.col, 2);
    }

    #[test]
    fn backspace_at_origin_is_a_no_op() {
        let b = editor_backspace(&editor_from_text("x"));
        assert_eq!(text_of(&b), "x");
    }

    #[test]
    fn delete_at_end_of_line_joins_the_next_line() {
        let mut b = editor_from_text("ab\ncd");
        b = editor_move(&b, EditorMoveKey::End, 10);
        b = editor_delete(&b);
        assert_eq!(text_of(&b), "abcd");
    }

    #[test]
    fn left_at_origin_of_line_two_lands_at_end_of_line_one() {
        let b = editor_move(&editor_from_text("ab\ncd"), EditorMoveKey::Down, 10);
        let l = editor_move(&b, EditorMoveKey::Left, 10);
        assert_eq!(l.row, 0);
        assert_eq!(l.col, 2);
    }

    #[test]
    fn up_and_down_hold_a_goal_column_across_shorter_lines() {
        let mut b = editor_from_text("long line here\nx\nanother longer line");
        b = editor_move(&b, EditorMoveKey::End, 10); // (0,14), goal 14
        b = editor_move(&b, EditorMoveKey::Down, 1); // clamped to "x"
        assert_eq!(b.col, 1);
        b = editor_move(&b, EditorMoveKey::Down, 1); // goal held → col 14
        assert_eq!(b.col, 14);
        b = editor_move(&b, EditorMoveKey::Up, 1); // goal STILL held → "x"
        assert_eq!(b.col, 1);
        b = editor_move(&b, EditorMoveKey::Up, 1); // back where the goal pointed
        assert_eq!(b.col, 14);
    }

    #[test]
    fn home_and_end() {
        let mut b = editor_from_text("abcd");
        b = editor_move(&b, EditorMoveKey::End, 10);
        assert_eq!(b.col, 4);
        b = editor_move(&b, EditorMoveKey::Home, 10);
        assert_eq!(b.col, 0);
    }

    #[test]
    fn page_keys_move_by_the_given_page_size() {
        let lines = (0..40)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut b = editor_from_text(&lines);
        b = editor_move(&b, EditorMoveKey::PageDown, 20);
        assert_eq!(b.row, 20);
        b = editor_move(&b, EditorMoveKey::PageUp, 20);
        assert_eq!(b.row, 0);
    }

    #[test]
    fn editor_apply_keys_maps_ink_flags_and_ignores_everything_else() {
        assert_eq!(
            editor_apply_keys(&EditorKey {
                up_arrow: true,
                ..Default::default()
            }),
            Some(EditorMoveKey::Up)
        );
        assert_eq!(
            editor_apply_keys(&EditorKey {
                page_down: true,
                ..Default::default()
            }),
            Some(EditorMoveKey::PageDown)
        );
        assert_eq!(editor_apply_keys(&EditorKey::default()), None);
        // Left wins over up when both flags are set (same order as TS).
        assert_eq!(
            editor_apply_keys(&EditorKey {
                left_arrow: true,
                up_arrow: true,
                ..Default::default()
            }),
            Some(EditorMoveKey::Left)
        );
    }

    #[test]
    fn untouched_buffer_is_clean_and_any_edit_is_dirty() {
        let b = editor_from_text("same");
        assert!(!editor_is_dirty(&b, "same"));
        assert!(editor_is_dirty(&editor_insert(&b, "!"), "same"));
    }

    #[test]
    fn a_file_with_tabs_or_crlf_line_endings_is_not_dirty_on_open() {
        assert!(!editor_is_dirty(
            &editor_from_text("a\r\nb\n"),
            "a\r\nb\r\n"
        ));
        assert!(!editor_is_dirty(&editor_from_text("a  b"), "a\tb"));
        assert!(editor_is_dirty(
            &editor_insert(&editor_from_text("a\r\nb"), "!"),
            "a\r\nb"
        ));
    }

    #[test]
    fn the_cursor_row_is_always_inside_the_window() {
        let lines = (0..50)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut b = editor_from_text(&lines);
        for _ in 0..45 {
            b = editor_move(&b, EditorMoveKey::Down, 1);
        }
        let v = editor_viewport(&b, 0, 0, 20, 80);
        assert!(v.first_row <= b.row);
        assert!(v.first_row + 20 > b.row);
        assert!(v.rows.iter().any(|r| r.is_cursor_row));
    }

    #[test]
    fn long_lines_scroll_horizontally_to_keep_the_cursor_visible() {
        let b = editor_from_text(&"a".repeat(200));
        let moved = editor_move(&b, EditorMoveKey::End, 10);
        let v = editor_viewport(&moved, 0, 0, 10, 80);
        assert!(v.first_col > 0);
        assert!(v.first_col + 80 >= moved.col + 1);
        // Edge-following puts the cursor on the last visible column, so the
        // last row shows 79 characters (first_col 121 → slice 121..200).
        assert_eq!(v.first_col, 121);
        assert_eq!(v.rows[0].text.chars().count(), 79);
    }

    #[test]
    fn clamp_view_edge_follows_in_both_directions() {
        assert_eq!(clamp_view(25, 0, 20), 6);
        assert_eq!(clamp_view(2, 10, 20), 2);
        assert_eq!(clamp_view(10, 5, 20), 5);
    }
}
