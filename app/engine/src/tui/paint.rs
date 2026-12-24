//! The diffed frame writer (`src/tui/index.tsx` — the renderer, R8b).
//!
//! The TS entry point mounts the app with Ink and turns on Ink's incremental
//! writer (`incrementalRendering: true`): Ink keeps the frame it believes is
//! on the screen and rewrites only the rows that changed, so a 12fps spinner
//! tick costs one row and a keystroke repaints the prompt row alone instead of
//! flickering a whole screen. That is the behaviour this module is for: the
//! port's screens already render into a [`Canvas`], and this turns the next
//! canvas into the bytes that bring the terminal up to it.
//!
//! The writer remembers the last frame it painted and diffs against it:
//!
//! - rows whose ANSI text is unchanged are skipped — no cursor move, no write;
//! - a changed row is addressed absolutely (`ESC [ {row} ; 1 H`), cleared
//!   (`ESC [ 2 K`) and then drawn, so a shorter line never leaves the tail of
//!   the longer one behind;
//! - the first frame, and the first after [`FrameWriter::invalidate`], clears
//!   the screen and paints every row. `invalidate` is the port's
//!   `forceRepaint`: after a prompt or `$EDITOR` borrowed the terminal, or the
//!   window was resized, the screen is not what the writer remembers and a
//!   diff would leave garbage on it;
//! - a frame identical to the one on screen writes NOTHING (`""`), which is
//!   what makes a spinner tick that lands on the same frame free;
//! - the cursor is parked on the reserved row below the frame ([`RESERVED_ROWS`]
//!   in [`super::terminal`]), so it never sits in the middle of the app.
//!
//! Deliberately pure: no terminal, no clock, no threads. The driver writes
//! the returned bytes through the stdout gate and reads the size back into
//! the canvas.

use super::canvas::Canvas;

/// Erase the whole display and home the cursor — the first frame after the
/// screen was not ours (boot, `invalidate`).
pub const CLEAR_SCREEN: &str = "\x1b[2J\x1b[H";

/// Erase the line the cursor is on, without moving it (`ESC [ 2 K`).
pub const CLEAR_LINE: &str = "\x1b[2K";

/// The bytes that park the cursor at the start of one row (`ESC [ {row} ; 1 H`).
pub fn move_to(row: usize) -> String {
    format!("\x1b[{};1H", row)
}

/// The screen diff: the rows last painted, and the rules above.
///
/// One writer per screen: it is the terminal's memory of the frame, so it
/// must live as long as the alternate screen does.
#[derive(Debug, Default)]
pub struct FrameWriter {
    /// The ANSI row text last painted, `None` before the first frame and after
    /// an [`FrameWriter::invalidate`].
    prev: Option<Vec<String>>,
}

impl FrameWriter {
    pub fn new() -> Self {
        Self { prev: None }
    }

    /// Forget the frame on screen: the next [`FrameWriter::write`] repaints
    /// every row on a cleared screen.
    ///
    /// The port's `forceRepaint`: called when something else owned the
    /// terminal (`$EDITOR`, a `@clack` prompt), when the window size changed,
    /// and after the app comes back from a prompt borrow.
    pub fn invalidate(&mut self) {
        self.prev = None;
    }

    /// Whether a frame is on the screen that the next write can diff against.
    pub fn has_frame(&self) -> bool {
        self.prev.is_some()
    }

    /// The bytes that bring the terminal from the frame on screen to `canvas`.
    ///
    /// Empty when there is nothing to change: the canvas is byte-identical to
    /// the frame on screen (and that frame is current).
    pub fn write(&mut self, canvas: &Canvas) -> String {
        let rows: Vec<String> = (0..canvas.height()).map(|y| canvas.ansi_line(y)).collect();
        if rows.is_empty() {
            // Nothing to paint: an empty frame is not a frame (and clearing the
            // screen for it would wipe a terminal it never drew on).
            self.prev = Some(rows);
            return String::new();
        }
        let full = match &self.prev {
            Some(prev) => prev.len() != rows.len(),
            None => true,
        };
        let mut out = String::new();
        if full {
            out.push_str(CLEAR_SCREEN);
        }
        for (y, row) in rows.iter().enumerate() {
            let changed = match &self.prev {
                Some(prev) if !full => prev.get(y) != Some(row),
                _ => true,
            };
            if changed {
                out.push_str(&move_to(y + 1));
                out.push_str(CLEAR_LINE);
                out.push_str(row);
            }
        }
        if !out.is_empty() {
            // Park the cursor on the reserved row under the frame: the frame
            // is drawn top-down and the last row must not leave it inside the
            // app.
            out.push_str(&move_to(rows.len() + 1));
        }
        self.prev = Some(rows);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::canvas::{Color, Style};

    fn frame(rows: &[&str]) -> Canvas {
        let cols = rows.iter().map(|r| r.chars().count()).max().unwrap_or(0);
        let mut canvas = Canvas::new(cols.max(1), rows.len());
        for (y, row) in rows.iter().enumerate() {
            canvas.put(0, y, row);
        }
        canvas
    }

    #[test]
    fn the_first_frame_clears_the_screen_and_paints_every_row() {
        let mut writer = FrameWriter::new();
        assert!(!writer.has_frame());
        let out = writer.write(&frame(&["hello", "world"]));
        assert_eq!(
            out,
            format!(
                "{CLEAR_SCREEN}\
                 {one}\x1b[2Khello\
                 {two}\x1b[2Kworld\
                 {park}",
                one = move_to(1),
                two = move_to(2),
                park = move_to(3)
            )
        );
        assert!(writer.has_frame());
        // The literal escapes, not the constants: a wrong constant cannot make
        // this pass.
        assert!(out.starts_with("\x1b[2J\x1b[H"));
        assert!(out.contains("\x1b[1;1H\x1b[2Khello"));
        assert!(out.contains("\x1b[2;1H\x1b[2Kworld"));
        assert!(out.ends_with("\x1b[3;1H"));
    }

    #[test]
    fn an_identical_frame_writes_nothing() {
        let mut writer = FrameWriter::new();
        let canvas = frame(&["same", "frame"]);
        assert!(!writer.write(&canvas).is_empty());
        // Ink's diff: a repaint with nothing new is free — not even a cursor
        // move.
        assert_eq!(writer.write(&canvas), "");
        assert_eq!(writer.write(&frame(&["same", "frame"])), "");
    }

    #[test]
    fn only_the_changed_row_is_rewritten() {
        let mut writer = FrameWriter::new();
        writer.write(&frame(&["row one", "row two", "row three"]));
        let out = writer.write(&frame(&["row one", "ROW TWO", "row three"]));
        // The changed row is addressed, cleared and drawn; the unchanged ones
        // are not touched at all.
        assert_eq!(out, format!("{}\x1b[2KROW TWO{}", move_to(2), move_to(4)));
        assert!(!out.contains("row one"));
        assert!(!out.contains("row three"));
        assert!(!out.contains(CLEAR_SCREEN));
    }

    #[test]
    fn a_changed_row_is_cleared_first_so_no_tail_survives() {
        let mut writer = FrameWriter::new();
        writer.write(&frame(&["a long line of text", "second"]));
        let out = writer.write(&frame(&["short", "second"]));
        assert!(out.contains(&format!("{}\x1b[2Kshort", move_to(1))));
        // Clear comes before the text, so the old tail is erased rather than
        // left showing after `short`.
        let clear = out.find(CLEAR_LINE).unwrap();
        let text = out.find("short").unwrap();
        assert!(clear < text);
    }

    #[test]
    fn a_styled_row_carries_its_sgr_sequences_in_the_diff() {
        let mut writer = FrameWriter::new();
        let mut canvas = Canvas::new(8, 2);
        canvas.put_styled(0, 0, "ok", Style::new().fg(Color::Green).bold());
        canvas.put(0, 1, "plain");
        writer.write(&canvas);

        let mut next = Canvas::new(8, 2);
        next.put_styled(0, 0, "ok", Style::new().fg(Color::Green).bold());
        next.put_styled(0, 1, "bad", Style::new().fg(Color::Red));
        let out = writer.write(&next);
        // Only row 2 is rewritten, and it carries the red run and the reset.
        assert!(out.contains("\x1b[2;1H\x1b[2K\x1b[0;31mbad\x1b[0m"));
        // The unchanged styled row (green bold `ok`) is not re-emitted.
        assert!(!out.contains("\x1b[0;1;32m"));
    }

    #[test]
    fn invalidate_repaints_every_row_on_a_cleared_screen() {
        let mut writer = FrameWriter::new();
        let canvas = frame(&["one", "two"]);
        writer.write(&canvas);
        // Same frame: nothing to do.
        assert_eq!(writer.write(&canvas), "");
        // After a prompt borrow the screen is not ours any more: the same
        // frame must be painted again, in full.
        writer.invalidate();
        assert!(!writer.has_frame());
        let out = writer.write(&canvas);
        assert!(out.starts_with(CLEAR_SCREEN));
        assert!(out.contains(&format!("{}\x1b[2Kone", move_to(1))));
        assert!(out.contains(&format!("{}\x1b[2Ktwo", move_to(2))));
        assert!(out.ends_with(&move_to(3)));
    }

    #[test]
    fn a_resized_frame_repaints_in_full() {
        let mut writer = FrameWriter::new();
        writer.write(&frame(&["one", "two"]));
        // A taller window is a different frame shape: every row, cleared
        // screen first, even for rows whose text did not change.
        let out = writer.write(&frame(&["one", "two", "three"]));
        assert!(out.starts_with(CLEAR_SCREEN));
        assert!(out.contains(&format!("{}\x1b[2Kone", move_to(1))));
        assert!(out.contains(&format!("{}\x1b[2Ktwo", move_to(2))));
        assert!(out.contains(&format!("{}\x1b[2Kthree", move_to(3))));
        // And a shorter one too.
        let out = writer.write(&frame(&["one"]));
        assert!(out.starts_with(CLEAR_SCREEN));
        assert!(out.contains(&format!("{}\x1b[2Kone", move_to(1))));
        assert!(out.ends_with(&move_to(2)));
    }

    #[test]
    fn the_cursor_is_parked_on_the_reserved_row_below_the_frame() {
        let mut writer = FrameWriter::new();
        let out = writer.write(&frame(&["one", "two", "three"]));
        // Row 4 of a 3-row frame is the row `RESERVED_ROWS` leaves unpainted.
        assert!(out.ends_with("\x1b[4;1H"));
        // A diff moves it to the same park, never inside the frame.
        let out = writer.write(&frame(&["one", "TWO", "three"]));
        assert!(out.ends_with("\x1b[4;1H"));
    }

    #[test]
    fn an_empty_canvas_paints_nothing() {
        let mut writer = FrameWriter::new();
        assert_eq!(writer.write(&Canvas::new(10, 0)), "");
        assert!(writer.has_frame());
        assert_eq!(writer.write(&Canvas::new(10, 0)), "");
    }
}
