//! The editing core of the file editor, as a pure reducer
//! (`src/tui/editorBuffer.ts`), R8.
//!
//! Text in, next state out: no React, no Ink, no I/O. The screen
//! (`file_editor.rs`) is a shell over this module, exactly like `FileEditor.tsx`
//! is a shell over `editorBuffer.ts`.
//!
//! A chunk is whatever the terminal delivered — a keystroke, a bracketed
//! paste, a batch of both — and newlines inside it are CHARACTERS, never
//! submit signals. There is no submit here, so a chunk is simply inserted,
//! newlines and all.
//!
//! Columns are Unicode scalar values (characters), where the TypeScript counts
//! UTF-16 code units (`String.length` / `String.slice`). The two agree for
//! everything up to U+FFFF; an astral character (an emoji) counts one here and
//! two there — the same convention as the other R8 screens.

/// The buffer: text as lines plus a cursor and its goal column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorBuffer {
    pub lines: Vec<String>,
    /// Cursor row, 0-based, always a valid index into `lines`.
    pub row: usize,
    /// Cursor column, 0-based, always ≤ the current line's length.
    pub col: usize,
    /// The column the cursor is TRYING to hold when moving vertically across
    /// shorter lines — standard goal-column behaviour.
    pub goal: usize,
}

/// How many characters `s` holds.
fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Split `s` at character index `n`: `(before, after)`.
fn char_split(s: &str, n: usize) -> (&str, &str) {
    match s.char_indices().nth(n) {
        Some((i, _)) => s.split_at(i),
        None => (s, ""),
    }
}

/// Characters `from..to` of `s`.
fn char_slice(s: &str, from: usize, to: usize) -> String {
    s.chars().skip(from).take(to.saturating_sub(from)).collect()
}

/// `text.split(/\r\n|\r|\n/)` — CRLF, bare CR and LF are all line breaks.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push(&text[start..i]);
            i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&text[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(&text[start..]);
    out
}

/// Tabs become two spaces: markdown does not want literal tabs, and a tab's
/// width is whatever the terminal feels like today.
fn normalise_line(line: &str) -> String {
    line.replace('\t', "  ")
}

/// Build the next buffer from the (already mutated) `lines`.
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

/// A VERTICAL move: `col` follows the goal column, clamped to the line, but
/// the goal itself is kept — crossing a shorter line must not shrink it.
fn vmove(buf: &EditorBuffer, row: usize) -> EditorBuffer {
    let len = buf.lines.get(row).map(|l| char_len(l)).unwrap_or(0);
    EditorBuffer {
        lines: buf.lines.clone(),
        row,
        col: buf.goal.min(len),
        goal: buf.goal,
    }
}

/// A direction key `editorMove` understands.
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

impl EditorBuffer {
    /// `editorFromText`: load a file's text, CRLF/CR normalised and tabs
    /// widened to two spaces.
    pub fn from_text(text: &str) -> Self {
        let lines: Vec<String> = if text.is_empty() {
            vec![String::new()]
        } else {
            split_lines(text).into_iter().map(normalise_line).collect()
        };
        EditorBuffer {
            lines,
            row: 0,
            col: 0,
            goal: 0,
        }
    }

    /// `editorText`: the buffer as the file is written back.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Insert a chunk of text at the cursor — a keystroke, a paste, or
    /// anything in between. Newlines split the line; tabs become two spaces.
    pub fn insert(&self, chunk: &str) -> EditorBuffer {
        let normalized = chunk
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "  ");
        if normalized.is_empty() {
            return self.clone();
        }
        let parts: Vec<&str> = normalized.split('\n').collect();
        let mut lines = self.lines.clone();
        let line = lines.get(self.row).cloned().unwrap_or_default();
        let (before, after) = char_split(&line, self.col);
        if parts.len() == 1 {
            lines[self.row] = format!("{before}{normalized}{after}");
            return at(lines, self.row, self.col + char_len(&normalized));
        }
        let first = format!("{before}{}", parts[0]);
        let last = format!("{}{after}", parts[parts.len() - 1]);
        let mut replacement = Vec::with_capacity(parts.len());
        replacement.push(first);
        for part in &parts[1..parts.len() - 1] {
            replacement.push((*part).to_string());
        }
        replacement.push(last);
        lines.splice(self.row..self.row + 1, replacement);
        at(
            lines,
            self.row + parts.len() - 1,
            char_len(parts[parts.len() - 1]),
        )
    }

    /// `editorInsertNewline`: split the line at the cursor.
    pub fn insert_newline(&self) -> EditorBuffer {
        self.insert("\n")
    }

    /// `editorBackspace`: delete before the cursor, joining lines at column 0.
    pub fn backspace(&self) -> EditorBuffer {
        if self.row == 0 && self.col == 0 {
            return self.clone();
        }
        let mut lines = self.lines.clone();
        if self.col == 0 {
            // Join with the previous line, landing at the seam.
            let prev = lines[self.row - 1].clone();
            let seam = char_len(&prev);
            lines[self.row - 1] = format!("{prev}{}", lines[self.row]);
            lines.remove(self.row);
            return at(lines, self.row - 1, seam);
        }
        let line = lines[self.row].clone();
        let (head, tail) = char_split(&line, self.col - 1);
        let (_, after) = char_split(tail, 1);
        lines[self.row] = format!("{head}{after}");
        at(lines, self.row, self.col - 1)
    }

    /// `editorDelete`: delete at the cursor, joining the next line at the end.
    pub fn delete(&self) -> EditorBuffer {
        let line = self.lines[self.row].clone();
        if self.col < char_len(&line) {
            let mut lines = self.lines.clone();
            let (head, tail) = char_split(&line, self.col);
            let (_, after) = char_split(tail, 1);
            lines[self.row] = format!("{head}{after}");
            return at(lines, self.row, self.col);
        }
        if self.row == self.lines.len() - 1 {
            return self.clone();
        }
        let mut lines = self.lines.clone();
        lines[self.row] = format!("{line}{}", lines[self.row + 1]);
        lines.remove(self.row + 1);
        at(lines, self.row, self.col)
    }

    /// `editorMove`: one cursor movement. `page_rows` is how far pageUp and
    /// pageDown jump (the screen passes its text-area height).
    pub fn move_cursor(&self, key: EditorMoveKey, page_rows: usize) -> EditorBuffer {
        let last = self.lines.len() - 1;
        match key {
            EditorMoveKey::Left => {
                if self.row == 0 && self.col == 0 {
                    return self.clone();
                }
                if self.col > 0 {
                    return at(self.lines.clone(), self.row, self.col - 1);
                }
                let prev_len = self
                    .lines
                    .get(self.row - 1)
                    .map(|l| char_len(l))
                    .unwrap_or(0);
                at(self.lines.clone(), self.row - 1, prev_len)
            }
            EditorMoveKey::Right => {
                let len = self.lines.get(self.row).map(|l| char_len(l)).unwrap_or(0);
                if self.col < len {
                    return at(self.lines.clone(), self.row, self.col + 1);
                }
                if self.row < last {
                    return at(self.lines.clone(), self.row + 1, 0);
                }
                self.clone()
            }
            EditorMoveKey::Up => {
                if self.row == 0 {
                    return vmove(self, 0);
                }
                vmove(self, self.row - 1)
            }
            EditorMoveKey::Down => {
                if self.row == last {
                    return vmove(self, last);
                }
                vmove(self, self.row + 1)
            }
            EditorMoveKey::Home => at(self.lines.clone(), self.row, 0),
            EditorMoveKey::End => {
                let len = self.lines.get(self.row).map(|l| char_len(l)).unwrap_or(0);
                at(self.lines.clone(), self.row, len)
            }
            EditorMoveKey::PageUp => vmove(self, self.row.saturating_sub(page_rows)),
            EditorMoveKey::PageDown => vmove(self, (self.row + page_rows).min(last)),
        }
    }

    /// `editorIsDirty`: whether the buffer differs from the file it was loaded
    /// from. The original runs through the SAME normalisation the loader
    /// applies, so a file with tabs or Windows line endings is not dirty with
    /// zero keystrokes.
    pub fn is_dirty(&self, original: &str) -> bool {
        let baseline = split_lines(original)
            .into_iter()
            .map(normalise_line)
            .collect::<Vec<_>>()
            .join("\n");
        self.text() != baseline
    }

    /// `editorViewport`: the rows to render, cursor kept on screen.
    ///
    /// Edge-following: the window only moves when the cursor would leave it,
    /// so typing near the top does not drag the view around.
    pub fn viewport(
        &self,
        first_row: usize,
        first_col: usize,
        rows: usize,
        cols: usize,
    ) -> EditorViewport {
        let first = clamp_view(self.row, first_row, rows);
        let col = clamp_view(self.col, first_col, cols);
        let end = (first + rows).min(self.lines.len());
        let mut out = Vec::new();
        for r in first..end {
            out.push(EditorRow {
                text: char_slice(&self.lines[r], col, col + cols),
                is_cursor_row: r == self.row,
            });
        }
        EditorViewport {
            first_row: first,
            first_col: col,
            rows: out,
        }
    }
}

/// `clampView`: keep `cursor` inside the window starting at `first` of `rows`.
pub fn clamp_view(cursor: usize, first: usize, rows: usize) -> usize {
    if cursor < first {
        return cursor;
    }
    if cursor >= first + rows {
        return cursor + 1 - rows;
    }
    first
}

/// One rendered row of the viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorRow {
    pub text: String,
    pub is_cursor_row: bool,
}

/// The window the screen draws (`EditorViewport`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorViewport {
    pub first_row: usize,
    pub first_col: usize,
    pub rows: Vec<EditorRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_text_normalises_newlines_and_tabs() {
        let buf = EditorBuffer::from_text("a\r\nb\rc\nd\te");
        assert_eq!(buf.lines, vec!["a", "b", "c", "d  e"]);
        assert_eq!((buf.row, buf.col, buf.goal), (0, 0, 0));
        let empty = EditorBuffer::from_text("");
        assert_eq!(empty.lines, vec![""]);
        // A trailing newline keeps the empty last line.
        assert_eq!(EditorBuffer::from_text("a\n").lines, vec!["a", ""]);
    }

    #[test]
    fn insert_splits_lines_and_moves_the_cursor() {
        let buf = EditorBuffer::from_text("hello world");
        let buf = buf.move_cursor(EditorMoveKey::Right, 10);
        let buf = buf.move_cursor(EditorMoveKey::Right, 10);
        let buf = buf.insert("XY");
        assert_eq!(buf.text(), "heXYllo world");
        assert_eq!((buf.row, buf.col), (0, 4));
        let split = buf.insert(" one\ntwo\nthree ");
        assert_eq!(split.lines, vec!["heXY one", "two", "three llo world"]);
        assert_eq!((split.row, split.col), (2, 6));
        // An empty chunk is a no-op; tabs and CRLF normalise like the loader.
        assert_eq!(split.insert(""), split);
        assert_eq!(split.insert("\r\n\t"), split.insert("\n  "));
    }

    #[test]
    fn backspace_and_delete_join_and_remove() {
        let buf = EditorBuffer::from_text("ab\ncd");
        let end = buf.move_cursor(EditorMoveKey::End, 10);
        let joined = end.move_cursor(EditorMoveKey::Right, 10);
        assert_eq!((joined.row, joined.col), (1, 0));
        let joined = joined.backspace();
        assert_eq!(joined.text(), "abcd");
        assert_eq!((joined.row, joined.col), (0, 2));
        // Backspace at the very start is a no-op.
        let start = EditorBuffer::from_text("x");
        assert_eq!(start.backspace(), start);
        // Delete inside a line removes one character and keeps the column.
        let mid = EditorBuffer::from_text("abc").move_cursor(EditorMoveKey::Right, 10);
        let del = mid.delete();
        assert_eq!(del.text(), "ac");
        assert_eq!(del.col, 1);
        // Delete at end of line joins the next line; on the last line it is a no-op.
        let eol = EditorBuffer::from_text("ab\ncd").move_cursor(EditorMoveKey::End, 10);
        assert_eq!(eol.delete().text(), "abcd");
        let last = EditorBuffer::from_text("ab").move_cursor(EditorMoveKey::End, 10);
        assert_eq!(last.delete(), last);
    }

    #[test]
    fn vertical_moves_keep_the_goal_column() {
        let buf = EditorBuffer::from_text("abcdef\nxy\nabcdef");
        let right4 = |mut b: EditorBuffer| {
            for _ in 0..4 {
                b = b.move_cursor(EditorMoveKey::Right, 10);
            }
            b
        };
        let at4 = right4(buf);
        let down = at4.move_cursor(EditorMoveKey::Down, 10);
        assert_eq!((down.row, down.col, down.goal), (1, 2, 4));
        let down2 = down.move_cursor(EditorMoveKey::Down, 10);
        assert_eq!((down2.row, down2.col, down2.goal), (2, 4, 4));
        // Up clamps on the short line and keeps the goal too.
        let up = down2.move_cursor(EditorMoveKey::Up, 10);
        assert_eq!((up.row, up.col, up.goal), (1, 2, 4));
        // Up at the top clamps the column against the shorter line and keeps
        // the goal, so stepping back down restores the column.
        let mut short = EditorBuffer::from_text("xy\nabcdef");
        for _ in 0..6 {
            short = short.move_cursor(EditorMoveKey::Right, 10);
        }
        assert_eq!((short.row, short.col, short.goal), (1, 3, 3));
        let top = short.move_cursor(EditorMoveKey::Up, 10);
        assert_eq!((top.row, top.col, top.goal), (0, 2, 3));
        let back = top.move_cursor(EditorMoveKey::Down, 10);
        assert_eq!((back.row, back.col, back.goal), (1, 3, 3));
    }

    #[test]
    fn home_end_and_page_moves() {
        let buf = EditorBuffer::from_text("one\ntwo\nthree\nfour\nfive");
        let end = buf.move_cursor(EditorMoveKey::End, 10);
        assert_eq!((end.row, end.col), (0, 3));
        let down2 = end.move_cursor(EditorMoveKey::PageDown, 2);
        assert_eq!((down2.row, down2.col, down2.goal), (2, 3, 3));
        let up = down2.move_cursor(EditorMoveKey::PageUp, 2);
        assert_eq!((up.row, up.col), (0, 3));
        let home = up.move_cursor(EditorMoveKey::Home, 10);
        assert_eq!((home.row, home.col), (0, 0));
        // Right at the end of a line jumps to the start of the next; left at
        // column 0 jumps to the end of the previous line.
        let wrapped = EditorBuffer::from_text("one\ntwo")
            .move_cursor(EditorMoveKey::End, 10)
            .move_cursor(EditorMoveKey::Right, 10)
            .move_cursor(EditorMoveKey::Left, 10);
        assert_eq!((wrapped.row, wrapped.col), (0, 3));
    }

    #[test]
    fn dirty_ignores_normalisation_only_differences() {
        let original = "a\tb\r\nc";
        let buf = EditorBuffer::from_text(original);
        assert!(!buf.is_dirty(original));
        assert!(buf.insert("x").is_dirty(original));
        assert!(!buf.insert("x").backspace().is_dirty(original));
    }

    #[test]
    fn viewport_follows_the_cursor_and_slices_columns() {
        let buf = EditorBuffer::from_text(
            &(1..=60)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        // 45 downs from row 0 → row 45, window 35 tall → first 11 (line 12 at the top).
        let mut moved = buf;
        for _ in 0..45 {
            moved = moved.move_cursor(EditorMoveKey::Down, 35);
        }
        let view = moved.viewport(0, 0, 35, 110);
        assert_eq!(view.first_row, 11);
        assert_eq!(view.rows.len(), 35);
        assert_eq!(view.rows[0].text, "line 12");
        assert_eq!(view.rows[34].text, "line 46");
        assert!(view.rows[34].is_cursor_row);
        assert!(!view.rows[0].is_cursor_row);

        // Horizontal: cursor at column 120 with a 110-col window starts at 11.
        let mut scrolled = EditorBuffer::from_text(&"x".repeat(130));
        for _ in 0..120 {
            scrolled = scrolled.move_cursor(EditorMoveKey::Right, 35);
        }
        assert_eq!(scrolled.col, 120);
        let view = scrolled.viewport(0, 0, 35, 110);
        assert_eq!(view.first_col, 11);
        assert_eq!(view.rows[0].text.chars().count(), 110);
    }
}
