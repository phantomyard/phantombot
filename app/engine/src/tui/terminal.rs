//! Terminal ownership: the alternate screen, the window size, and the gate
//! that lets a line-mode prompt borrow the terminal back
//! (`src/tui/terminal.ts`).
//!
//! The TS module wraps Node's `process.stdout`; the Rust port keeps only the
//! decisions — which escapes to write, what size to lay out for, whether a
//! write passes the gate — and hands the bytes back to the caller. Nothing
//! here touches a real stream, so every rule is testable without a TTY.

/// Enter the alternate screen buffer, clear screen & scrollback, and park the
/// cursor at home.
pub const ALT_SCREEN_ON: &str = "\x1b[?1049h\x1b[2J\x1b[3J\x1b[H";
/// Leave it again, restoring the shell exactly as it was.
pub const ALT_SCREEN_OFF: &str = "\x1b[?1049l";

/// Application cursor-key mode (DECCKM), on and off.
///
/// Terminal.app turns the scroll wheel into ↑/↓ on the alternate screen ONLY
/// while the application has switched the cursor keys to application mode
/// (`?1h`), which is what `less` and `vim` do via terminfo's `smkx`.
/// `?1049l` does not restore this mode, so leaving full screen resets it
/// explicitly.
pub const CURSOR_KEYS_APP: &str = "\x1b[?1h";
/// Back to normal cursor keys (`ESC [ A`), what a shell expects.
pub const CURSOR_KEYS_NORMAL: &str = "\x1b[?1l";

/// Alternate scroll mode (`?1007`), saved on entry and restored on exit.
///
/// iTerm2 ignores DECCKM for the wheel and honours `?1007h` instead. Save it
/// with XTSAVE and restore it with XTRESTORE; never force it off, because
/// terminals such as Ghostty default it on and later alternate-screen apps
/// (`less`) rely on it.
pub const ALT_SCROLL_ON: &str = "\x1b[?1007s\x1b[?1007h";
/// Restore the saved mode where supported; otherwise leave it enabled.
pub const ALT_SCROLL_OFF: &str = "\x1b[?1007r";

/// What entering full screen writes: the buffer first, then the modes on it.
pub const FULL_SCREEN_ON: &str = "\x1b[?1049h\x1b[2J\x1b[3J\x1b[H\x1b[?1h\x1b[?1007s\x1b[?1007h";
/// What leaving writes: restore scroll mode and cursor keys, then the screen.
pub const FULL_SCREEN_OFF: &str = "\x1b[?1007r\x1b[?1l\x1b[?1049l";

/// Kitty keyboard protocol, flag 1 (disambiguate escape codes).
pub const KITTY_PUSH: &str = "\x1b[>1u";
/// Pop the kitty flags pushed by `KITTY_PUSH`. Extra pops are safely ignored.
pub const KITTY_POP: &str = "\x1b[<u";

/// Show the cursor again (`cliCursor.show`, Ink's unmount).
pub const SHOW_CURSOR: &str = "\x1b[?25h";

/// What a fatal signal writes before the process exits: leave the alternate
/// screen (restoring scroll mode and cursor keys), pop the kitty flags and
/// show the cursor again. Composed once as a static string because a signal
/// handler cannot walk the stateful restore path (`restore()` in
/// `startTui`); a test keeps it in step with [`FULL_SCREEN_OFF`],
/// [`KITTY_POP`] and [`SHOW_CURSOR`]. The termios the raw mode replaced is put
/// back by `super::terminal_port::restore_signal_termios` before these bytes
/// go out.
pub const SIGNAL_RESTORE: &str = "\x1b[?1007r\x1b[?1l\x1b[?1049l\x1b[<u\x1b[?25h";

/// `cursorNextLine` — what Ink emits to step over an unchanged line.
pub const CURSOR_NEXT_LINE: &str = "\x1b[E";

/// One window row is deliberately left unpainted so Ink stays on its
/// incremental path instead of clearing the whole terminal on every frame.
pub const RESERVED_ROWS: usize = 1;

/// Window size, as measured by the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub rows: usize,
    pub columns: usize,
}

/// Conservative fallbacks: a pipe reports neither.
pub const DEFAULT_SIZE: TerminalSize = TerminalSize {
    rows: 24,
    columns: 80,
};

/// `terminalSize(stdout)`: zero or absent is as useless as undefined and must
/// not reach the layout engine as a height.
pub fn terminal_size(rows: Option<usize>, columns: Option<usize>) -> TerminalSize {
    TerminalSize {
        rows: rows.filter(|r| *r > 0).unwrap_or(DEFAULT_SIZE.rows),
        columns: columns.filter(|c| *c > 0).unwrap_or(DEFAULT_SIZE.columns),
    }
}

/// Height the root box paints: the window, less the reserved row.
pub fn render_rows(size: TerminalSize) -> usize {
    size.rows.saturating_sub(RESERVED_ROWS).max(1)
}

/// How many rows a scrolling region may use: the painted height minus the
/// chrome drawn around it. Clamped to at least one row so a tiny window
/// renders something rather than throwing at the layout engine.
pub fn viewport_rows(size: TerminalSize, chrome_rows: usize) -> usize {
    render_rows(size).saturating_sub(chrome_rows).max(1)
}

/// Drop one trailing line advance per frame: a `\n`, or the `cursorNextLine`
/// Ink emits instead when the last line did not change.
///
/// Ink's incremental writer positions the next frame from where it thinks the
/// cursor is (the last line of the block); the trailing newline leaves it one
/// row lower, so every frame is written a row further down until the window
/// scrolls. The gate drops that one advance so the arithmetic holds.
pub fn trim_frame_advance(chunk: &str) -> &str {
    if let Some(stripped) = chunk.strip_suffix('\n') {
        return stripped;
    }
    if let Some(stripped) = chunk.strip_suffix(CURSOR_NEXT_LINE) {
        return stripped;
    }
    chunk
}

/// The alternate-screen bracket.
///
/// `enter` and `restore` are idempotent — exit handlers overlap (`exit`,
/// `SIGINT`, and the `finally` all call it) — and each returns the bytes to
/// write, or `None` when the state already matched. A second `?1049l` would
/// pop the user's shell out of a screen buffer it never entered.
#[derive(Debug, Default)]
pub struct FullScreen {
    active: bool,
}

impl FullScreen {
    pub fn new() -> Self {
        Self { active: false }
    }

    /// Enter on construction, as `enterFullScreen()` does.
    pub fn enter_full_screen() -> (Self, Option<&'static str>) {
        let mut screen = Self::new();
        let write = screen.enter();
        (screen, write)
    }

    pub fn enter(&mut self) -> Option<&'static str> {
        if self.active {
            return None;
        }
        self.active = true;
        Some(FULL_SCREEN_ON)
    }

    pub fn restore(&mut self) -> Option<&'static str> {
        if !self.active {
            return None;
        }
        self.active = false;
        Some(FULL_SCREEN_OFF)
    }

    pub fn active(&self) -> bool {
        self.active
    }
}

/// A write gate in front of stdout.
///
/// While a line-mode prompt (or `$EDITOR`) owns the terminal, Ink's writes are
/// dropped: an Ink re-render landing mid-prompt would interleave two
/// applications on one screen. `columns` reads through to the real stream
/// unless overridden, so a resize during a prompt is still seen.
///
/// Divergence note (R9 wiring): the TS `gatedStdout` facade also trims only
/// `string` chunks and forwards `Uint8Array` chunks untouched, and delegates
/// `rows`, `isTTY`, `on/off/once/removeListener` and `emit` to the real
/// stream. `write(&str)` here covers the string path; whoever wires the gate
/// into the renderer must keep the binary passthrough and the listener
/// delegation.
#[derive(Debug, Default)]
pub struct StdoutGate {
    suspended: bool,
    columns_override: Option<usize>,
}

impl StdoutGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn suspend(&mut self) {
        self.suspended = true;
    }

    pub fn resume(&mut self) {
        self.suspended = false;
    }

    pub fn suspended(&self) -> bool {
        self.suspended
    }

    /// Lie about the terminal width to Ink, or stop lying (`None`).
    pub fn set_columns(&mut self, columns: Option<usize>) {
        self.columns_override = columns;
    }

    /// The width the gate reports: the override, else the real stream's.
    pub fn columns(&self, real: Option<usize>) -> Option<usize> {
        self.columns_override.or(real)
    }

    /// What a write of `chunk` should emit: `None` while suspended, otherwise
    /// the chunk with one trailing line advance trimmed.
    pub fn write<'a>(&self, chunk: &'a str) -> Option<&'a str> {
        if self.suspended {
            None
        } else {
            Some(trim_frame_advance(chunk))
        }
    }
}

/// Force Ink to repaint the WHOLE frame after something else owned the screen.
///
/// Ink keeps the frame it believes is on the screen and writes only the diff,
/// so after `$EDITOR` has wiped the alternate screen the next render matches
/// byte for byte and writes nothing. The one supported path that drops that
/// belief is Ink's own resize handler, on the branch where the terminal got
/// NARROWER: claim one column less, emit `resize`, hand the real width back,
/// emit `resize` again. No Ink internals are touched.
pub fn force_repaint(
    gate: &mut StdoutGate,
    real_columns: Option<usize>,
    mut emit_resize: impl FnMut(Option<usize>),
) {
    // `stdout.columns ?? 80` in TS is a nullish check, so an explicit 0 is
    // kept: it claims `max(1, 0 - 1) = 1` and restores 0, as TS does.
    // (`terminal_size` is different — TS checks `> 0` there, so 0 falls back
    // to 80.)
    let width = real_columns.unwrap_or(80);
    gate.set_columns(Some(width.saturating_sub(1).max(1)));
    emit_resize(gate.columns(real_columns));
    gate.set_columns(None);
    emit_resize(gate.columns(real_columns));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_window_and_falls_back_without_a_tty() {
        assert_eq!(
            terminal_size(Some(51), Some(137)),
            TerminalSize {
                rows: 51,
                columns: 137
            }
        );
        // A pipe reports neither; zero is as useless as undefined.
        assert_eq!(terminal_size(None, None), DEFAULT_SIZE);
        assert_eq!(terminal_size(Some(0), Some(0)), DEFAULT_SIZE);
    }

    #[test]
    fn viewport_rows_subtracts_the_chrome_and_the_reserved_row() {
        let size = TerminalSize {
            rows: 40,
            columns: 80,
        };
        assert_eq!(viewport_rows(size, 10), 40 - RESERVED_ROWS - 10);
        // A 6-row terminal is absurd but must still render something.
        let tiny = TerminalSize {
            rows: 6,
            columns: 80,
        };
        assert_eq!(viewport_rows(tiny, 10), 1);
    }

    #[test]
    fn render_rows_never_goes_below_one() {
        assert_eq!(
            render_rows(TerminalSize {
                rows: 1,
                columns: 80
            }),
            1
        );
        assert_eq!(
            render_rows(TerminalSize {
                rows: 0,
                columns: 80
            }),
            1
        );
    }

    #[test]
    fn enters_on_construction_and_restores_exactly_once() {
        let (mut screen, first) = FullScreen::enter_full_screen();
        assert_eq!(first, Some(FULL_SCREEN_ON));
        assert_eq!(screen.restore(), Some(FULL_SCREEN_OFF));
        // Idempotent: exit handlers overlap.
        assert_eq!(screen.restore(), None);
        assert_eq!(screen.enter(), Some(FULL_SCREEN_ON));
        assert_eq!(screen.enter(), None);
    }

    // Literal escapes, not the module's constants, so a wrong constant cannot
    // make this pass.
    #[test]
    fn switches_the_cursor_keys_to_application_mode_and_back_727() {
        let entered = FULL_SCREEN_ON;
        assert!(entered.contains("\x1b[?1049h"));
        assert!(entered.contains("\x1b[?1h"));
        // After the buffer switch, so the mode is set on the screen the app uses.
        assert!(entered.find("\x1b[?1h") > entered.find("\x1b[?1049h"));

        let left = FULL_SCREEN_OFF;
        // `?1049l` does not restore DECCKM.
        assert!(left.contains("\x1b[?1l"));
        assert!(left.find("\x1b[?1l") < left.find("\x1b[?1049l"));
    }

    #[test]
    fn saves_alternate_scroll_mode_before_enabling_it_and_restores_before_leaving() {
        let entered = FULL_SCREEN_ON;
        assert!(entered.contains("\x1b[?1007s"));
        assert!(entered.contains("\x1b[?1007h"));
        assert!(entered.find("\x1b[?1007s") < entered.find("\x1b[?1007h"));
        assert!(entered.find("\x1b[?1007h") > entered.find("\x1b[?1049h"));

        let left = FULL_SCREEN_OFF;
        // Restore the prior state; never force the mode off.
        assert!(left.contains("\x1b[?1007r"));
        assert!(!left.contains("\x1b[?1007l"));
        assert!(left.find("\x1b[?1007r") < left.find("\x1b[?1049l"));
    }

    #[test]
    fn gate_drops_writes_while_suspended_and_passes_them_again_after() {
        let mut gate = StdoutGate::new();
        assert_eq!(gate.write("frame 1"), Some("frame 1"));
        gate.suspend();
        // An Ink re-render arriving while a prompt owns the terminal would
        // interleave two applications on one screen.
        assert_eq!(gate.write("frame 2"), None);
        assert!(gate.suspended());
        gate.resume();
        assert_eq!(gate.write("frame 3"), Some("frame 3"));
    }

    #[test]
    fn gate_trims_one_trailing_line_advance_per_frame() {
        assert_eq!(trim_frame_advance("row\n"), "row");
        assert_eq!(trim_frame_advance("row\n\n"), "row\n");
        assert_eq!(
            trim_frame_advance("row\u{1b}[E"),
            "row",
            "cursorNextLine is dropped whole"
        );
        assert_eq!(trim_frame_advance("row"), "row");
        // Only a trailing advance is dropped — an escape mid-frame is Ink's.
        assert_eq!(trim_frame_advance("\u{1b}[Erow"), "\u{1b}[Erow");
    }

    #[test]
    fn gate_reads_size_through_unless_overridden() {
        let mut gate = StdoutGate::new();
        assert_eq!(gate.columns(Some(100)), Some(100));
        gate.set_columns(Some(99));
        assert_eq!(gate.columns(Some(60)), Some(99));
        gate.set_columns(None);
        assert_eq!(gate.columns(Some(60)), Some(60));
    }

    #[test]
    fn force_repaint_claims_one_column_less_then_hands_the_real_width_back() {
        let mut gate = StdoutGate::new();
        let mut widths: Vec<Option<usize>> = Vec::new();
        force_repaint(&mut gate, Some(100), |width| widths.push(width));
        assert_eq!(widths, vec![Some(99), Some(100)]);
        // A one-column terminal still claims at least one column.
        let mut widths: Vec<Option<usize>> = Vec::new();
        force_repaint(&mut gate, Some(1), |width| widths.push(width));
        assert_eq!(widths, vec![Some(1), Some(1)]);
        // No width reported at all falls back to 80, as TS does.
        let mut widths: Vec<Option<usize>> = Vec::new();
        force_repaint(&mut gate, None, |width| widths.push(width));
        assert_eq!(widths, vec![Some(79), None]);
        // An explicit 0 is not nullish: TS claims 1 and restores 0.
        let mut widths: Vec<Option<usize>> = Vec::new();
        force_repaint(&mut gate, Some(0), |width| widths.push(width));
        assert_eq!(widths, vec![Some(1), Some(0)]);
    }

    #[test]
    fn the_signal_restore_is_the_full_screen_off_plus_the_kitty_pop_and_show_cursor() {
        assert_eq!(
            SIGNAL_RESTORE,
            format!("{FULL_SCREEN_OFF}{KITTY_POP}{SHOW_CURSOR}"),
            "a signal handler cannot call restore(), so the static bytes must match it"
        );
    }
}
