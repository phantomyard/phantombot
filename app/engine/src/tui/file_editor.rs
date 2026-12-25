//! Screen — the file editor (`src/tui/screens/FileEditor.tsx`), R8.
//!
//! For the caller: a file that does not exist yet is a NEW file and must open as
//! [`FileEditorState::loaded`] with empty text, never as
//! [`FileEditorState::load_failed`] (the TypeScript screen treats ENOENT that
//! way); `load_failed` is for a file that exists and cannot be read.
//!
//! The file editor is an APP SCREEN, not a borrowed vim: a viewport-rendered
//! textarea, a save, a discard. All editing behaviour lives in the pure
//! reducer (`editor_buffer.rs`); this module is the shell: the key map, the
//! live state and the layout.
//!
//! Safety is the point, not the looks: `esc` on a clean file leaves
//! immediately, `esc` on a dirty file opens the extract menu before
//! discarding, and a file that failed to READ shows the error and never lets a
//! save through (an unreadable file must not collapse to an empty buffer that
//! `ctrl+s` writes back over the real contents).
//!
//! File I/O is the caller's: [`FileEditorState::apply_key`] returns
//! [`FileEditorAction::Save`] with the text to write, and the caller reports
//! back with [`FileEditorState::save_succeeded`] or
//! [`FileEditorState::save_failed`]. That is how the TypeScript screen talks to
//! `Bun.file` / `Bun.write` asynchronously.
//!
//! No frame in `app/tui-frames/` covers this screen; the rendered frames below
//! are pinned from a live Ink mount of `FileEditorScreen` in the App's
//! full-height box (100x40). Long lines: Ink's own wrap help is used
//! ([`super::layout::wrap_text`]) — the TypeScript mount currently grows
//! its row to two lines without telling the layout, so the continuation
//! overlaps the next row; the Rust layout instead lays each visual line in
//! sequence (the documented Ink wrap, without the overlap).

use super::canvas::{Canvas, Color, Style};
use super::editor_buffer::{
    clamp_view, editor_backspace, editor_delete, editor_from_text, editor_insert,
    editor_insert_newline, editor_is_dirty, editor_move, editor_text, editor_viewport,
    EditorBuffer,
};
use super::frame::{draw_frame, FooterKey, FrameSpec, FRAME_CHROME_ROWS};
use super::layout::wrap_text;
use super::theme::*;

/// Rows of chrome the editor draws around its text area, inside the frame.
pub const EDITOR_CHROME_ROWS: usize = 3;

/// Columns budgeted for the text area before horizontal scrolling.
pub const VIEW_COLS: usize = 110;

/// The exit menu, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEditorMenu {
    SaveAndExit,
    DiscardChanges,
    Cancel,
}

/// The menu rows, in order (`MENU` in FileEditor.tsx).
pub const MENU: [FileEditorMenu; 3] = [
    FileEditorMenu::SaveAndExit,
    FileEditorMenu::DiscardChanges,
    FileEditorMenu::Cancel,
];

impl FileEditorMenu {
    /// The row's label.
    pub fn label(&self) -> &'static str {
        match self {
            FileEditorMenu::SaveAndExit => "Save & exit",
            FileEditorMenu::DiscardChanges => "Discard changes",
            FileEditorMenu::Cancel => "Cancel",
        }
    }

    /// The row's icon.
    pub fn icon(&self) -> &'static str {
        match self {
            FileEditorMenu::SaveAndExit => BADGE_SAVE,
            FileEditorMenu::DiscardChanges => BADGE_CANCEL,
            FileEditorMenu::Cancel => BADGE_BACK,
        }
    }
}

/// What the screen answers when it leaves (`FileEditorResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditorResult {
    /// The file was written.
    pub saved: bool,
    /// The buffer differed from the loaded file, whether saved or discarded.
    pub changed: bool,
    /// Present when saving failed; the user stays on the screen.
    pub error: Option<String>,
}

/// `useInput` key class for this screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEditorKey {
    Escape,
    Return,
    Backspace,
    Delete,
    Tab,
    /// `ctrl+s`.
    CtrlS,
    UpArrow,
    DownArrow,
    LeftArrow,
    RightArrow,
    Home,
    End,
    PageUp,
    PageDown,
    /// Printable input carrying no ctrl/meta modifier.
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEditorAction {
    /// The key did nothing.
    None,
    /// The screen's own state changed (the caller re-renders).
    Handled,
    /// Write `text` to the file; on success call
    /// [`FileEditorState::save_succeeded`], on failure
    /// [`FileEditorState::save_failed`]. `exit` is true for "Save & exit".
    Save { text: String, exit: bool },
    /// Leave the screen with this result.
    Exit(FileEditorResult),
}

/// The screen's live state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditorState {
    original: Option<String>,
    buf: Option<EditorBuffer>,
    pub first_row: usize,
    pub first_col: usize,
    pub menu_open: bool,
    pub menu_cursor: usize,
    pub save_error: Option<String>,
    pub load_error: Option<String>,
}

impl FileEditorState {
    /// Before the file has loaded.
    pub fn loading() -> Self {
        FileEditorState {
            original: None,
            buf: None,
            first_row: 0,
            first_col: 0,
            menu_open: false,
            menu_cursor: 0,
            save_error: None,
            load_error: None,
        }
    }

    /// The file loaded: the buffer starts at 1:1 with the file's text.
    pub fn loaded(text: &str) -> Self {
        FileEditorState {
            original: Some(text.to_string()),
            buf: Some(editor_from_text(text)),
            first_row: 0,
            first_col: 0,
            menu_open: false,
            menu_cursor: 0,
            save_error: None,
            load_error: None,
        }
    }

    /// The read failed: there is no buffer to edit, and saving would be
    /// destructive. `esc` is the only way out.
    pub fn load_failed(message: impl Into<String>) -> Self {
        FileEditorState {
            original: None,
            buf: None,
            first_row: 0,
            first_col: 0,
            menu_open: false,
            menu_cursor: 0,
            save_error: None,
            load_error: Some(message.into()),
        }
    }

    /// Mount the editor on `path` the way `FileEditor.tsx`'s `useEffect`
    /// reads the file: a file that does not exist yet is a NEW file and opens
    /// as an empty buffer ([`FileEditorState::loaded`]); any other read
    /// failure opens as [`FileEditorState::load_failed`], so the buffer can
    /// never be saved back over a file it could not read. Bytes are decoded
    /// the way `Bun.file().text()` does — invalid UTF-8 becomes U+FFFD, never
    /// a failed open.
    pub fn open(path: &str) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => FileEditorState::loaded(&String::from_utf8_lossy(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                FileEditorState::loaded("")
            }
            Err(error) => FileEditorState::load_failed(error.to_string()),
        }
    }

    /// The buffer, once the file is open.
    pub fn buffer(&self) -> Option<&EditorBuffer> {
        self.buf.as_ref()
    }

    /// Whether the buffer differs from the file it was loaded from.
    pub fn is_dirty(&self) -> bool {
        match (&self.buf, &self.original) {
            (Some(buf), Some(original)) => editor_is_dirty(buf, original),
            _ => false,
        }
    }

    /// Apply one keypress exactly as `FileEditor.tsx`'s `useInput` does.
    /// `text_rows` is the text area height of the current render.
    pub fn apply_key(&mut self, key: FileEditorKey, text_rows: usize) -> FileEditorAction {
        if self.load_error.is_some() {
            // The file never opened; there is no buffer to edit.
            if key == FileEditorKey::Escape {
                return FileEditorAction::Exit(FileEditorResult {
                    saved: false,
                    changed: false,
                    error: None,
                });
            }
            return FileEditorAction::None;
        }
        let Some(buf) = self.buf.clone() else {
            return FileEditorAction::None;
        };

        if self.menu_open {
            match key {
                FileEditorKey::UpArrow => {
                    self.menu_cursor = self.menu_cursor.saturating_sub(1);
                    return FileEditorAction::Handled;
                }
                FileEditorKey::DownArrow => {
                    self.menu_cursor = (self.menu_cursor + 1).min(MENU.len() - 1);
                    return FileEditorAction::Handled;
                }
                FileEditorKey::Return => {
                    let choice = MENU[self.menu_cursor.min(MENU.len() - 1)];
                    self.menu_open = false;
                    return match choice {
                        FileEditorMenu::SaveAndExit => FileEditorAction::Save {
                            text: editor_text(&buf),
                            exit: true,
                        },
                        FileEditorMenu::DiscardChanges => {
                            FileEditorAction::Exit(FileEditorResult {
                                saved: false,
                                changed: true,
                                error: None,
                            })
                        }
                        FileEditorMenu::Cancel => FileEditorAction::Handled,
                    };
                }
                FileEditorKey::Escape => {
                    self.menu_open = false;
                    return FileEditorAction::Handled;
                }
                _ => return FileEditorAction::None,
            }
        }

        if key == FileEditorKey::Escape {
            // Esc IS the go back. A clean file goes straight back; a dirty
            // one asks, because "discard my edits" must never be one
            // accidental key.
            if !self.is_dirty() {
                return FileEditorAction::Exit(FileEditorResult {
                    saved: false,
                    changed: false,
                    error: None,
                });
            }
            self.menu_cursor = 0;
            self.menu_open = true;
            return FileEditorAction::Handled;
        }

        if key == FileEditorKey::CtrlS {
            return FileEditorAction::Save {
                text: editor_text(&buf),
                exit: false,
            };
        }

        if let Some(move_key) = move_key(&key) {
            let next = editor_move(&buf, move_key, text_rows as i64);
            self.first_row = clamp_view(next.row, self.first_row, text_rows);
            self.first_col = clamp_view(next.col, self.first_col, VIEW_COLS);
            self.buf = Some(next);
            return FileEditorAction::Handled;
        }

        let next = match key {
            FileEditorKey::Return => editor_insert_newline(&buf),
            FileEditorKey::Backspace => editor_backspace(&buf),
            FileEditorKey::Delete => editor_delete(&buf),
            FileEditorKey::Tab => editor_insert(&buf, "\t"),
            FileEditorKey::Char(text) => editor_insert(&buf, &text),
            _ => return FileEditorAction::None,
        };
        self.buf = Some(next);
        FileEditorAction::Handled
    }

    /// The write succeeded: the buffer now matches the file, `ctrl+s` does not
    /// leave, "Save & exit" does.
    pub fn save_succeeded(&mut self, text: &str, exit: bool) -> FileEditorAction {
        self.original = Some(text.to_string());
        if exit {
            FileEditorAction::Exit(FileEditorResult {
                saved: true,
                changed: true,
                error: None,
            })
        } else {
            FileEditorAction::Handled
        }
    }

    /// The write failed: the error is shown and the user stays on the screen.
    pub fn save_failed(&mut self, message: impl Into<String>) -> FileEditorAction {
        self.save_error = Some(message.into());
        FileEditorAction::Handled
    }
}

/// `editorApplyKeys`: map the cursor keys onto a move.
fn move_key(key: &FileEditorKey) -> Option<super::editor_buffer::EditorMoveKey> {
    use super::editor_buffer::EditorMoveKey::*;
    match key {
        FileEditorKey::LeftArrow => Some(Left),
        FileEditorKey::RightArrow => Some(Right),
        FileEditorKey::UpArrow => Some(Up),
        FileEditorKey::DownArrow => Some(Down),
        FileEditorKey::Home => Some(Home),
        FileEditorKey::End => Some(End),
        FileEditorKey::PageUp => Some(PageUp),
        FileEditorKey::PageDown => Some(PageDown),
        _ => None,
    }
}

/// The text-area height for a terminal of `rows` rows, minus the frame chrome
/// and the menu / error blocks when they are showing (at least 3 rows).
pub fn text_rows(rows: usize, menu_open: bool, save_error: bool) -> usize {
    let root_rows = rows.saturating_sub(1).max(1);
    let mut t = root_rows
        .saturating_sub(EDITOR_CHROME_ROWS + FRAME_CHROME_ROWS)
        .max(1);
    if menu_open {
        t = t.saturating_sub(MENU.len() + 1);
    }
    if save_error {
        t = t.saturating_sub(1);
    }
    t.max(3)
}

const FOOTER_BACK: [FooterKey; 1] = [FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
}];

fn footer_editor(dirty: bool) -> [FooterKey; 2] {
    [
        FooterKey {
            icon: Some(BADGE_SAVE),
            key: "ctrl+s",
            label: "Save",
        },
        FooterKey {
            icon: Some(BADGE_BACK),
            key: "esc",
            label: if dirty { "Menu" } else { "Back" },
        },
    ]
}

/// Draw one menu row: selection pointer, icon, 16-col label, right-aligned
/// activate hint on the selected row.
fn draw_menu_row(
    canvas: &mut Canvas,
    left: usize,
    width: usize,
    y: usize,
    item: FileEditorMenu,
    selected: bool,
) {
    // `Selectable`: the pointer is accent+bold when current, gray otherwise.
    canvas.put_styled(
        left,
        y,
        if selected { GLYPH_SELECTED } else { " " },
        selectable_pointer_style(selected),
    );
    // `MenuItem`: icon accent when selected, dim otherwise.
    canvas.put_styled(
        left + 4,
        y,
        item.icon(),
        if selected {
            accent_style()
        } else {
            dim_style()
        },
    );
    // `MenuItem`: label bold accent on the selected row, default colour
    // otherwise (`color={selected ? theme.accent : undefined}`).
    let label_style = if selected {
        accent_style().bold()
    } else {
        Style::new()
    };
    canvas.put_styled(left + 6, y, &truncate_to(item.label(), 16), label_style);
    if selected {
        // The `fullWidth` Selectable row fill spans the whole row, then the
        // selection bar (`<Text backgroundColor={selected ? theme.accent :
        // undefined}> `) paints its one accent cell in front of the icon.
        canvas.paint_bg(left, y, width, COLOR_ROW);
        canvas.paint_bg(left + 2, y, 1, COLOR_ACCENT);
        // ` ↵ ` right-aligned, reversed in the bar accent: theme.accent
        // background with black text. Its last cell is the row's last column.
        canvas.put_styled(
            left + width - 3,
            y,
            " ↵ ",
            Style::new().bg(COLOR_ACCENT).fg(Color::Black),
        );
    }
}

fn truncate_to(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

/// Render the editor into a fresh `cols` x `rows` canvas.
///
/// The caller loads the file and calls [`FileEditorState::loaded`] or
/// [`FileEditorState::load_failed`]; this function only draws.
pub fn render_file_editor(
    state: &FileEditorState,
    persona_name: &str,
    filename: &str,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let title = ["phantombot", persona_name, "edit", filename];

    // The file never opened (still loading, or the read failed).
    let Some(buf) = state.buf.as_ref() else {
        let spec = FrameSpec {
            title: &title,
            status: None,
            status_color: None,
            footer: &FOOTER_BACK,
        };
        let body = draw_frame(&mut canvas, rows, &spec, version);
        match &state.load_error {
            Some(err) => canvas.put_styled(
                body.left,
                body.top,
                &format!("cannot read {filename}: {err}"),
                bad_style(),
            ),
            None => canvas.put_styled(
                body.left,
                body.top,
                &format!("loading {filename}…"),
                dim_style(),
            ),
        }
        return canvas;
    };

    let dirty = state.is_dirty();
    let status = {
        let pos = format!("{}:{}", buf.row + 1, buf.col + 1);
        if dirty {
            format!("{GLYPH_UP} modified · {pos}")
        } else {
            pos
        }
    };
    let footer = footer_editor(dirty);
    let spec = FrameSpec {
        title: &title,
        status: Some(status),
        status_color: None,
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);

    let text_height = text_rows(rows, state.menu_open, state.save_error.is_some());
    let view = editor_viewport(
        buf,
        state.first_row,
        state.first_col,
        text_height,
        VIEW_COLS,
    );

    // The text area: each viewport row rendered as Ink wraps it.
    let mut y = body.top;
    for row in &view.rows {
        let raw = if row.text.is_empty() {
            " ".to_string()
        } else {
            row.text.clone()
        };
        for line in wrap_text(&raw, body.width) {
            if y < body.bottom {
                canvas.put(body.left, y, &line);
            }
            y += 1;
        }
    }

    // The exit menu renders under the text (marginTop 1).
    if state.menu_open {
        let menu_top = body.top + text_height + 1;
        for (i, item) in MENU.iter().enumerate() {
            let menu_y = menu_top + i;
            if menu_y >= body.bottom {
                break;
            }
            draw_menu_row(
                &mut canvas,
                body.left,
                body.width,
                menu_y,
                *item,
                i == state.menu_cursor,
            );
        }
    }

    if let Some(err) = &state.save_error {
        let offset = if state.menu_open { MENU.len() + 1 } else { 0 };
        let err_y = body.top + text_height + offset;
        if err_y < body.bottom {
            canvas.put_styled(
                body.left,
                err_y,
                &format!("save failed: {err}"),
                warn_style(),
            );
        }
    }

    // The cursor cell is `cursor_cell`: blue background, bar-bg text
    // (`FileEditor.tsx` line 232, `backgroundColor={theme.bar.accent}`
    // `color={theme.bar.bg}`).
    if let Some((x, y)) = cursor_cell(state, cols, rows) {
        canvas.style_cell(x, y, cursor_style());
    }

    canvas
}

/// The cursor's cell paint: `theme.bar.accent` (blue) background with
/// `theme.bar.bg` (blackBright) text, as `FileEditor.tsx` paints it.
fn cursor_style() -> Style {
    use super::theme::{COLOR_BAR_ACCENT, COLOR_BAR_BG};
    Style::new().bg(COLOR_BAR_ACCENT).fg(COLOR_BAR_BG)
}

/// The cell the cursor sits on (`None` while loading or when the file failed
/// to open). The style layer colours this one cell; the golden frames strip
/// styling, so the character itself stays in the canvas.
pub fn cursor_cell(state: &FileEditorState, cols: usize, rows: usize) -> Option<(usize, usize)> {
    let buf = state.buf.as_ref()?;
    let text_height = text_rows(rows, state.menu_open, state.save_error.is_some());
    let body = frame_body(cols, rows);
    let view = editor_viewport(
        buf,
        state.first_row,
        state.first_col,
        text_height,
        VIEW_COLS,
    );
    let mut y = body.0;
    for row in &view.rows {
        let raw = if row.text.is_empty() {
            " ".to_string()
        } else {
            row.text.clone()
        };
        let wrapped = wrap_text(&raw, body.1);
        if row.is_cursor_row {
            let rel = buf.col.saturating_sub(view.first_col);
            let mut offset = 0usize;
            let chars: Vec<char> = raw.chars().collect();
            for (j, line) in wrapped.iter().enumerate() {
                // The wrap drops the space it breaks on: skip it, or the
                // cursor drifts one cell right per wrapped line.
                let mut next = offset + line.chars().count();
                if let Some(following) = wrapped.get(j + 1) {
                    let start: Vec<char> = following.chars().collect();
                    if chars.get(next) == Some(&' ') && !chars[next..].starts_with(&start) {
                        next += 1;
                    }
                }
                if rel < next || j == wrapped.len() - 1 {
                    // Past the end of the text the cursor is a blank cell.
                    return Some((body.2 + rel.saturating_sub(offset), y + j));
                }
                offset = next;
            }
        }
        y += wrapped.len();
    }
    None
}

/// `(body.top, body.width, body.left)` for the bare frame: the cursor helper
/// needs the same geometry `draw_frame` returns.
fn frame_body(cols: usize, _rows: usize) -> (usize, usize, usize) {
    // Mirrors `draw_frame`: header row 0, body margin row 1, body from row 2
    // one column in, two columns of padding.
    (2, cols.saturating_sub(2), 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";
    const COLS: usize = 100;
    const ROWS: usize = 40;

    fn assert_rows(canvas: &Canvas, expected: &[(usize, &str)]) {
        for (y, line) in expected {
            assert_eq!(&canvas.line(*y), line, "row {y}");
        }
    }

    fn render(state: &FileEditorState, filename: &str) -> Canvas {
        render_file_editor(state, "alice", filename, VERSION, COLS, ROWS)
    }

    /// The header bar laid out as Ink renders it: the crumb on the left, the
    /// status right-aligned so its last cell is the last painted column.
    fn header(filename: &str, status: &str) -> String {
        let head = format!(" phantombot v{VERSION} ▸ alice ▸ edit ▸ {filename}");
        let width = COLS - 1;
        let gap = width.saturating_sub(head.chars().count() + status.chars().count());
        format!("{head}{}{status}", " ".repeat(gap))
    }

    fn assert_header(canvas: &Canvas, filename: &str, status: &str) {
        assert_eq!(canvas.line(0), header(filename, status), "row 0");
    }

    #[test]
    fn clean_frame_matches_the_ink_render() {
        let state = FileEditorState::loaded("# Soul\nbe brief");
        let canvas = render(&state, "SOUL.md");
        assert_header(&canvas, "SOUL.md", "1:1");
        assert_rows(
            &canvas,
            &[
                (2, " # Soul"),
                (3, " be brief"),
                (38, " ✓ ctrl+s Save ← esc Back"),
            ],
        );
        // Nothing between the footer and the bottom.
        assert_eq!(canvas.line(39), "");
    }

    #[test]
    fn dirty_frame_shows_the_modified_status_and_menu_hint() {
        let mut state = FileEditorState::loaded("# Soul\nbe brief");
        assert_eq!(
            state.apply_key(FileEditorKey::Char("X".to_string()), 35),
            FileEditorAction::Handled
        );
        let canvas = render(&state, "SOUL.md");
        assert_header(&canvas, "SOUL.md", "● modified · 1:2");
        assert_rows(
            &canvas,
            &[
                (2, " X# Soul"),
                (3, " be brief"),
                (38, " ✓ ctrl+s Save ← esc Menu"),
            ],
        );
        assert_eq!(cursor_cell(&state, COLS, ROWS), Some((2, 2)));
    }

    #[test]
    fn esc_on_a_clean_file_leaves_unchanged() {
        let mut state = FileEditorState::loaded("unchanged");
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Exit(FileEditorResult {
                saved: false,
                changed: false,
                error: None,
            })
        );
        assert!(!state.menu_open);
    }

    #[test]
    fn esc_on_a_dirty_file_opens_the_menu_and_discard_leaves() {
        let mut state = FileEditorState::loaded("original");
        state.apply_key(FileEditorKey::Char("X".to_string()), 35);
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Handled
        );
        assert!(state.menu_open);
        let canvas = render(&state, "SOUL.md");
        assert_header(&canvas, "SOUL.md", "● modified · 1:2");
        assert_rows(
            &canvas,
            &[
                (2, " Xoriginal"),
                (
                    34,
                    " ▸   ✓ Save & exit                                                                               ↵",
                ),
                (35, "     ✗ Discard changes"),
                (36, "     ← Cancel"),
                (38, " ✓ ctrl+s Save ← esc Menu"),
            ],
        );
        // Esc inside the menu cancels back to the editor.
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Handled
        );
        assert!(!state.menu_open);
        // Dirty again → menu, down to Discard changes, return leaves the file alone.
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Handled
        );
        let down = state.apply_key(FileEditorKey::DownArrow, 35);
        assert_eq!(down, FileEditorAction::Handled);
        assert_eq!(state.menu_cursor, 1);
        let canvas = render(&state, "SOUL.md");
        assert_rows(
            &canvas,
            &[
                (34, "     ✓ Save & exit"),
                (
                    35,
                    " ▸   ✗ Discard changes                                                                           ↵",
                ),
                (36, "     ← Cancel"),
            ],
        );
        assert_eq!(
            state.apply_key(FileEditorKey::Return, 35),
            FileEditorAction::Exit(FileEditorResult {
                saved: false,
                changed: true,
                error: None,
            })
        );
    }

    #[test]
    fn cursor_at_end_of_line_sits_past_the_last_character() {
        let mut state = FileEditorState::loaded("ab\ncd");
        assert_eq!(
            state.apply_key(FileEditorKey::End, 35),
            FileEditorAction::Handled
        );
        assert_eq!(state.buffer().unwrap().col, 2);
        assert_eq!(cursor_cell(&state, COLS, ROWS), Some((3, 2)));
        // Typing to EOL keeps the cursor one cell past the new text.
        assert_eq!(
            state.apply_key(FileEditorKey::Char("c".to_string()), 35),
            FileEditorAction::Handled
        );
        assert_eq!(cursor_cell(&state, COLS, ROWS), Some((4, 2)));
        // Down then End: past the text on the last row too.
        state.apply_key(FileEditorKey::DownArrow, 35);
        state.apply_key(FileEditorKey::End, 35);
        assert_eq!(cursor_cell(&state, COLS, ROWS), Some((3, 3)));
    }

    #[test]
    fn save_and_exit_asks_the_caller_to_write_and_then_leaves() {
        let mut state = FileEditorState::loaded("before");
        for c in "hello ".chars() {
            state.apply_key(FileEditorKey::Char(c.to_string()), 35);
        }
        state.apply_key(FileEditorKey::Escape, 35);
        let action = state.apply_key(FileEditorKey::Return, 35);
        assert_eq!(
            action,
            FileEditorAction::Save {
                text: "hello before".to_string(),
                exit: true
            }
        );
        let exit = state.save_succeeded("hello before", true);
        assert_eq!(
            exit,
            FileEditorAction::Exit(FileEditorResult {
                saved: true,
                changed: true,
                error: None,
            })
        );
        assert_eq!(state.original.as_deref(), Some("hello before"));
        assert!(!state.is_dirty());
    }

    #[test]
    fn ctrl_s_saves_in_place_without_leaving() {
        let mut state = FileEditorState::loaded("who");
        state.apply_key(FileEditorKey::Char("a".to_string()), 35);
        let action = state.apply_key(FileEditorKey::CtrlS, 35);
        assert_eq!(
            action,
            FileEditorAction::Save {
                text: "awho".to_string(),
                exit: false
            }
        );
        assert_eq!(
            state.save_succeeded("awho", false),
            FileEditorAction::Handled
        );
        assert!(!state.is_dirty());
        // Cursor kept: 1:2.
        assert_eq!(cursor_cell(&state, COLS, ROWS), Some((2, 2)));
    }

    #[test]
    fn save_failure_shows_the_error_and_stays() {
        let mut state = FileEditorState::loaded("x\n");
        state.apply_key(FileEditorKey::RightArrow, 35);
        state.apply_key(FileEditorKey::Char("Z".to_string()), 35);
        let action = state.apply_key(FileEditorKey::CtrlS, 35);
        assert!(matches!(action, FileEditorAction::Save { exit: false, .. }));
        state.save_failed("EACCES: permission denied");
        assert!(state.is_dirty());
        let canvas = render(&state, "RO.md");
        assert_header(&canvas, "RO.md", "● modified · 1:3");
        assert_rows(
            &canvas,
            &[
                (2, " xZ"),
                (36, " save failed: EACCES: permission denied"),
                (38, " ✓ ctrl+s Save ← esc Menu"),
            ],
        );
    }

    #[test]
    fn failed_save_error_sits_below_the_open_menu() {
        let mut state = FileEditorState::loaded("x\n");
        state.apply_key(FileEditorKey::Char("Z".to_string()), 35);
        state.apply_key(FileEditorKey::CtrlS, 35);
        state.save_failed("EACCES: permission denied");
        state.apply_key(FileEditorKey::Escape, 35);
        assert!(state.menu_open);
        let canvas = render(&state, "RO.md");
        assert_rows(
            &canvas,
            &[
                (2, " Zx"),
                (
                    33,
                    " ▸   ✓ Save & exit                                                                               ↵",
                ),
                (34, "     ✗ Discard changes"),
                (35, "     ← Cancel"),
                (36, " save failed: EACCES: permission denied"),
                (38, " ✓ ctrl+s Save ← esc Menu"),
            ],
        );
    }

    #[test]
    fn empty_file_renders_no_text_rows() {
        let state = FileEditorState::loaded("");
        let canvas = render(&state, "empty.md");
        assert_header(&canvas, "empty.md", "1:1");
        assert_rows(&canvas, &[(38, " ✓ ctrl+s Save ← esc Back")]);
        for y in 1..38 {
            assert_eq!(canvas.line(y), "", "row {y}");
        }
    }

    #[test]
    fn vertical_scroll_follows_the_cursor() {
        let text = (1..=60)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = FileEditorState::loaded(&text);
        for _ in 0..45 {
            state.apply_key(FileEditorKey::DownArrow, 35);
        }
        assert_eq!(state.first_row, 11);
        assert_eq!(state.buffer().unwrap().row, 45);
        let canvas = render(&state, "big.md");
        assert_header(&canvas, "big.md", "46:1");
        assert_rows(
            &canvas,
            &[
                (2, " line 12"),
                (36, " line 46"),
                (38, " ✓ ctrl+s Save ← esc Back"),
            ],
        );
    }

    #[test]
    fn unreadable_file_shows_the_error_and_only_esc_leaves() {
        let mut state = FileEditorState::load_failed("EACCES: permission denied");
        let canvas = render(&state, "locked.md");
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ alice ▸ edit ▸ locked.md"),
                (2, " cannot read locked.md: EACCES: permission denied"),
                (38, " ← esc Back"),
            ],
        );
        // ctrl+s must do nothing — the buffer never existed.
        assert_eq!(
            state.apply_key(FileEditorKey::CtrlS, 35),
            FileEditorAction::None
        );
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Exit(FileEditorResult {
                saved: false,
                changed: false,
                error: None,
            })
        );
        assert_eq!(cursor_cell(&state, COLS, ROWS), None);
    }

    #[test]
    fn loading_frame_shows_the_placeholder() {
        let mut state = FileEditorState::loading();
        let canvas = render(&state, "SOUL.md");
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ alice ▸ edit ▸ SOUL.md"),
                (2, " loading SOUL.md…"),
                (38, " ← esc Back"),
            ],
        );
        assert_eq!(
            state.apply_key(FileEditorKey::Char("a".to_string()), 35),
            FileEditorAction::None
        );
    }

    #[test]
    fn text_editing_keys_reach_the_reducer() {
        let mut state = FileEditorState::loaded("ab");
        assert_eq!(
            state.apply_key(FileEditorKey::End, 35),
            FileEditorAction::Handled
        );
        assert_eq!(
            state.apply_key(FileEditorKey::Return, 35),
            FileEditorAction::Handled
        );
        state.apply_key(FileEditorKey::Tab, 35);
        state.apply_key(FileEditorKey::Char("c".to_string()), 35);
        assert_eq!(editor_text(state.buffer().unwrap()), "ab\n  c");
        state.apply_key(FileEditorKey::Backspace, 35);
        assert_eq!(editor_text(state.buffer().unwrap()), "ab\n  ");
        state.apply_key(FileEditorKey::Home, 35);
        state.apply_key(FileEditorKey::Backspace, 35);
        assert_eq!(editor_text(state.buffer().unwrap()), "ab  ");
        state.apply_key(FileEditorKey::Delete, 35);
        assert_eq!(editor_text(state.buffer().unwrap()), "ab ");
        // Keys not bound do nothing.
        assert_eq!(
            state.apply_key(FileEditorKey::Other, 35),
            FileEditorAction::None
        );
    }

    #[test]
    fn cursor_stays_on_its_character_on_a_wrapped_line() {
        let text = format!("{} zebra tail", ["word"; 19].join(" "));
        let mut state = FileEditorState::loaded(&text);
        for (n, want) in text.chars().enumerate() {
            let (x, y) = cursor_cell(&state, COLS, ROWS).unwrap();
            let row = render(&state, "a.md").line(y);
            assert_eq!(row.chars().nth(x).unwrap_or(' '), want, "column {n}");
            state.apply_key(FileEditorKey::RightArrow, 35);
        }
    }

    #[test]
    fn the_ansi_frame_styles_the_editor_parts() {
        // Loading is dim; a read failure is bad.
        let loading = render(&FileEditorState::loading(), "SOUL.md");
        assert!(loading.ansi_line(2).contains("\x1b[0;90mloading SOUL.md…"));
        let failed = render(
            &FileEditorState::load_failed("EACCES: permission denied"),
            "locked.md",
        );
        assert!(failed
            .ansi_line(2)
            .contains("\x1b[0;31mcannot read locked.md: EACCES: permission denied"));

        // A dirty buffer with the exit menu open and a failed save.
        let mut state = FileEditorState::loaded("x\n");
        state.apply_key(FileEditorKey::Char("Z".to_string()), 35);
        state.apply_key(FileEditorKey::CtrlS, 35);
        state.save_failed("EACCES: permission denied");
        state.apply_key(FileEditorKey::Escape, 35);
        let canvas = render(&state, "RO.md");

        // The selected menu row: the full-width blackBright fill under the
        // accent bold pointer, the accent selection bar cell, the accent icon,
        // the bold accent label, and the reversed accent hint.
        let selected = canvas.ansi_line(33);
        assert!(selected.contains("\x1b[0;1;36;100m▸"));
        assert!(selected.contains("\x1b[0;46m "), "bar: {selected}");
        assert!(selected.contains("\x1b[0;36;100m✓"));
        assert!(selected.contains("\x1b[0;1;36;100mSave & exit"));
        assert!(selected.contains("\x1b[0;30;46m ↵ \x1b[0m"));

        // An unselected menu row: gray pointer, dim icon, plain label.
        let other = canvas.ansi_line(34);
        assert!(other.contains("\x1b[0;90m "));
        assert!(other.contains("\x1b[0;90m✗"));
        assert!(other.contains("\x1b[0m Discard changes"));
        assert!(!other.contains("0;37m"));

        // The save failure is warn.
        assert!(canvas
            .ansi_line(36)
            .contains("\x1b[0;33msave failed: EACCES: permission denied"));
    }

    #[test]
    fn the_cursor_cell_is_the_one_coloured_cell_in_the_frame() {
        let state = FileEditorState::loaded("abc");
        let canvas = render(&state, "SOUL.md");
        let (x, y) = cursor_cell(&state, COLS, ROWS).expect("cursor on screen");
        let ansi = canvas.ansi_line(y);
        // theme.bar.accent background (44), theme.bar.bg text (90), no reverse.
        assert_eq!(ansi.matches("\x1b[0;90;44m").count(), 1, "one cursor cell");
        assert!(!ansi.contains("\x1b[0;7m"));
        assert!(ansi.contains(&format!(
            "\x1b[0;90;44m{}",
            canvas.line(y).chars().nth(x).unwrap()
        )));
        assert_eq!(
            crate::tui::canvas::strip_ansi(&ansi).trim_end(),
            canvas.line(y)
        );
    }

    // --- opening the file from disk ---------------------------------------

    #[test]
    fn opening_a_missing_file_is_a_new_empty_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IDENTITY.md");
        let state = FileEditorState::open(path.to_str().unwrap());
        assert_eq!(
            state.load_error, None,
            "ENOENT is a new file, not a failure"
        );
        assert!(!state.is_dirty(), "a new file starts clean");
        let canvas = render(&state, "IDENTITY.md");
        assert_header(&canvas, "IDENTITY.md", "1:1");
    }

    #[test]
    fn opening_an_existing_file_reads_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SOUL.md");
        std::fs::write(&path, "be brief\n").unwrap();
        let mut state = FileEditorState::open(path.to_str().unwrap());
        assert_eq!(state.load_error, None);
        assert!(!state.is_dirty());
        // The buffer is the file's text, and it saves back unchanged.
        assert_eq!(
            state.apply_key(FileEditorKey::CtrlS, 35),
            FileEditorAction::Save {
                text: "be brief\n".to_string(),
                exit: false,
            }
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_opens_as_load_failed_and_esc_leaves() {
        let dir = tempfile::tempdir().unwrap();
        // A directory exists and cannot be read as a file: the one failure a
        // test can provoke without touching permissions.
        let state = FileEditorState::open(dir.path().to_str().unwrap());
        assert!(
            state.load_error.is_some(),
            "a read that is not ENOENT must refuse to open"
        );
        let mut state = state;
        assert_eq!(
            state.apply_key(FileEditorKey::CtrlS, 35),
            FileEditorAction::None,
            "there is no buffer to save"
        );
        assert_eq!(
            state.apply_key(FileEditorKey::Escape, 35),
            FileEditorAction::Exit(FileEditorResult {
                saved: false,
                changed: false,
                error: None,
            })
        );
    }
}
