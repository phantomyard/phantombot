//! A plain text grid the screens draw into: `cols` columns by `rows` rows.
//!
//! Every cell carries a character and a [`Style`]. The frame goldens are the
//! characters alone (`screen_of`), exactly as they were written before the
//! style layer landed; [`Canvas::ansi_screen`] renders the same grid with SGR
//! sequences per style run, the way the terminal receives it.

/// The named colours (`theme.ts` names, on the 16-colour SGR palette).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Gray,
    BlackBright,
    RedBright,
    GreenBright,
    YellowBright,
    BlueBright,
    MagentaBright,
    CyanBright,
    White,
    WhiteBright,
}

impl Color {
    /// The SGR number for a foreground (`30`–`37`, `90`–`97`).
    fn fg_sgr(self) -> u8 {
        match self {
            Color::Black => 30,
            Color::Red => 31,
            Color::Green => 32,
            Color::Yellow => 33,
            Color::Blue => 34,
            Color::Magenta => 35,
            Color::Cyan => 36,
            Color::Gray => 90,
            Color::BlackBright => 90,
            Color::RedBright => 91,
            Color::GreenBright => 92,
            Color::YellowBright => 93,
            Color::BlueBright => 94,
            Color::MagentaBright => 95,
            Color::CyanBright => 96,
            Color::White => 37,
            Color::WhiteBright => 97,
        }
    }

    /// The SGR number for a background (`40`–`47`, `100`–`107`).
    fn bg_sgr(self) -> u8 {
        self.fg_sgr() + 10
    }
}

/// The style attributes one cell can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub const fn new() -> Self {
        Style {
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            reverse: false,
        }
    }

    pub const fn fg(mut self, color: Color) -> Self {
        self.fg = Some(color);
        self
    }

    pub const fn bg(mut self, color: Color) -> Self {
        self.bg = Some(color);
        self
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub const fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub const fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }

    pub fn is_plain(&self) -> bool {
        *self == Style::default()
    }

    /// The SGR sequence that turns a terminal to this style, resetting first
    /// so a run never inherits attributes from the previous one.
    pub fn sgr(&self) -> String {
        if self.is_plain() {
            return "\x1b[0m".to_string();
        }
        let mut codes = vec!["0".to_string()];
        if self.bold {
            codes.push("1".to_string());
        }
        if self.dim {
            codes.push("2".to_string());
        }
        if self.italic {
            codes.push("3".to_string());
        }
        if self.underline {
            codes.push("4".to_string());
        }
        if self.reverse {
            codes.push("7".to_string());
        }
        if let Some(fg) = self.fg {
            codes.push(fg.fg_sgr().to_string());
        }
        if let Some(bg) = self.bg {
            codes.push(bg.bg_sgr().to_string());
        }
        format!("\x1b[{}m", codes.join(";"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cell {
    ch: char,
    style: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            style: Style::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Canvas {
    cols: usize,
    rows: Vec<Vec<Cell>>,
}

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Self {
        Canvas {
            cols,
            rows: vec![vec![Cell::default(); cols]; rows],
        }
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn height(&self) -> usize {
        self.rows.len()
    }

    /// Write plain `text` at `(x, y)`, clipped at the right edge and the
    /// canvas. Any style the cells had is cleared.
    pub fn put(&mut self, x: usize, y: usize, text: &str) {
        self.put_styled(x, y, text, Style::new());
    }

    /// Write `text` at `(x, y)` in `style`, clipped at the right edge and the
    /// canvas. Every written cell carries the same style.
    ///
    /// A control character (an escape, a tab) is drawn as a space: Ink strips
    /// them from every `<Text>`, and a cell holding one would otherwise reach
    /// the terminal as a command. One cell per character, so no caller moves.
    pub fn put_styled(&mut self, x: usize, y: usize, text: &str, style: Style) {
        let Some(row) = self.rows.get_mut(y) else {
            return;
        };
        for (i, c) in text.chars().enumerate() {
            let col = x + i;
            if col >= self.cols {
                break;
            }
            let ch = if c.is_control() { ' ' } else { c };
            row[col] = Cell { ch, style };
        }
    }

    /// Paint `style` under `width` cells starting at `(x, y)` without touching
    /// the characters — a bar background or a selected row.
    pub fn paint(&mut self, x: usize, y: usize, width: usize, style: Style) {
        let Some(row) = self.rows.get_mut(y) else {
            return;
        };
        for cell in row.iter_mut().take((x + width).min(self.cols)).skip(x) {
            cell.style = style;
        }
    }

    /// Set the BACKGROUND of `width` cells starting at `(x, y)`, leaving every
    /// foreground colour and attribute alone — the selected-row fill, which an
    /// Ink `Box` paints under the text it already styled.
    pub fn paint_bg(&mut self, x: usize, y: usize, width: usize, bg: Color) {
        let Some(row) = self.rows.get_mut(y) else {
            return;
        };
        for cell in row.iter_mut().take((x + width).min(self.cols)).skip(x) {
            cell.style.bg = Some(bg);
        }
    }

    /// Set the style of the single cell at `(x, y)` (the editor cursor).
    pub fn style_cell(&mut self, x: usize, y: usize, style: Style) {
        if let Some(cell) = self.rows.get_mut(y).and_then(|r| r.get_mut(x)) {
            cell.style = style;
        }
    }

    /// One rendered row, trailing spaces trimmed, as the frame goldens are.
    pub fn line(&self, y: usize) -> String {
        let raw: String = self
            .rows
            .get(y)
            .map(|r| r.iter().map(|c| c.ch).collect())
            .unwrap_or_default();
        raw.trim_end().to_string()
    }

    /// Every row rendered the way the goldens store them (no styling).
    pub fn screen(&self) -> String {
        let mut out = String::new();
        for y in 0..self.rows.len() {
            out.push_str(&self.line(y));
            out.push('\n');
        }
        out
    }

    /// One row with SGR sequences per style run, for the terminal.
    ///
    /// The row stops at the last cell that is visible either as a non-space
    /// character or as styling (a painted background must reach the edge), so
    /// plain trailing blanks stay omitted as in [`Canvas::line`].
    pub fn ansi_line(&self, y: usize) -> String {
        let Some(row) = self.rows.get(y) else {
            return String::new();
        };
        let end = row
            .iter()
            .rposition(|c| c.ch != ' ' || !c.style.is_plain())
            .map(|i| i + 1)
            .unwrap_or(0);
        let mut out = String::new();
        let mut current = Style::default();
        for cell in &row[..end] {
            if cell.style != current {
                out.push_str(&cell.style.sgr());
                current = cell.style;
            }
            out.push(cell.ch);
        }
        if !current.is_plain() {
            out.push_str("\x1b[0m");
        }
        out
    }

    /// Every row rendered with styling, the way a terminal paints it.
    pub fn ansi_screen(&self) -> String {
        let mut out = String::new();
        for y in 0..self.rows.len() {
            out.push_str(&self.ansi_line(y));
            out.push('\n');
        }
        out
    }
}

/// Drop SGR sequences from a rendered frame (`stripAnsi` for goldens).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_clips_at_the_right_edge() {
        let mut c = Canvas::new(5, 2);
        c.put(3, 0, "abcdef");
        assert_eq!(c.line(0), "   ab");
        c.put(10, 0, "x");
        assert_eq!(c.line(0), "   ab");
        c.put(0, 5, "off");
        assert_eq!(c.height(), 2);
    }

    #[test]
    fn control_characters_are_drawn_as_spaces() {
        // The bytes stay a cell each and reach the screen as blanks: an ESC in
        // a message must not become a terminal command, and a tab must not
        // move the rest of its row.
        let mut c = Canvas::new(10, 1);
        c.put(0, 0, "\x1b[2Jhi");
        assert_eq!(c.line(0), " [2Jhi");
        assert!(!c.ansi_line(0).contains('\x1b'));
        let mut c = Canvas::new(10, 1);
        c.put(0, 0, "a\tb");
        assert_eq!(c.line(0), "a b");
        assert!(!c.ansi_line(0).contains('\t'));
    }

    #[test]
    fn a_plain_canvas_emits_no_escapes() {
        let mut c = Canvas::new(6, 2);
        c.put(1, 0, "hi");
        assert_eq!(c.ansi_screen(), c.screen());
        assert!(!c.ansi_screen().contains('\x1b'));
    }

    #[test]
    fn put_styled_wraps_the_run_and_resets_after_it() {
        let mut c = Canvas::new(8, 1);
        c.put_styled(0, 0, "ok", Style::new().fg(Color::Green));
        c.put(3, 0, "x");
        assert_eq!(c.ansi_line(0), "\x1b[0;32mok\x1b[0m x");
        assert_eq!(c.line(0), "ok x");
    }

    #[test]
    fn attrs_join_in_one_sequence_reset_first() {
        let s = Style::new()
            .bold()
            .dim()
            .underline()
            .reverse()
            .fg(Color::Cyan)
            .bg(Color::BlueBright);
        assert_eq!(s.sgr(), "\x1b[0;1;2;4;7;36;104m");
        assert_eq!(Style::new().sgr(), "\x1b[0m");
        assert_eq!(Style::new().italic().sgr(), "\x1b[0;3m");
    }

    #[test]
    fn paint_keeps_characters_and_background_reaches_the_edge() {
        let mut c = Canvas::new(6, 1);
        c.put(0, 0, "hi");
        c.paint(
            0,
            0,
            6,
            Style::new().bg(Color::BlackBright).fg(Color::Black),
        );
        assert_eq!(c.line(0), "hi");
        // The styled spaces after the text are part of the painted bar.
        assert_eq!(c.ansi_line(0), "\x1b[0;30;100mhi    \x1b[0m");
    }

    #[test]
    fn changing_style_mid_row_emits_a_new_run() {
        let mut c = Canvas::new(4, 1);
        c.put_styled(0, 0, "a", Style::new().fg(Color::Red));
        c.put_styled(1, 0, "b", Style::new().fg(Color::Blue).bold());
        assert_eq!(c.ansi_line(0), "\x1b[0;31ma\x1b[0;1;34mb\x1b[0m");
    }

    #[test]
    fn style_cell_reverses_one_cell() {
        let mut c = Canvas::new(4, 1);
        c.put(0, 0, "abc");
        c.style_cell(1, 0, Style::new().reverse());
        assert_eq!(c.ansi_line(0), "a\x1b[0;7mb\x1b[0mc");
        assert_eq!(strip_ansi(&c.ansi_line(0)), "abc");
    }

    #[test]
    fn white_is_chalk_white_37_and_white_bright_is_97() {
        // chalk's `white` is SGR 37 and `whiteBright` is 97; the two row-label
        // colours in the screens are distinct.
        assert_eq!(Style::new().fg(Color::White).sgr(), "\x1b[0;37m");
        assert_eq!(Style::new().fg(Color::WhiteBright).sgr(), "\x1b[0;97m");
        assert_eq!(Style::new().bg(Color::WhiteBright).sgr(), "\x1b[0;107m");
    }

    #[test]
    fn paint_bg_keeps_the_foreground_it_lands_under() {
        // The selected-row fill goes on AFTER the text (a `Selectable` Box
        // paints behind its children), so it may only set the background.
        let mut c = Canvas::new(8, 1);
        c.put_styled(0, 0, "row", Style::new().fg(Color::WhiteBright).bold());
        c.paint_bg(0, 0, 6, Color::BlackBright);
        assert_eq!(c.ansi_line(0), "\x1b[0;1;97;100mrow\x1b[0;100m   \x1b[0m");
        // The plain golden line trims the filled blanks as it always has.
        assert_eq!(c.line(0), "row");
    }

    #[test]
    fn strip_ansi_keeps_the_plain_characters() {
        let mut c = Canvas::new(10, 2);
        c.put(0, 0, "hello");
        c.paint(
            0,
            0,
            10,
            Style::new().bg(Color::BlackBright).fg(Color::Black),
        );
        c.put_styled(0, 1, "warn", Style::new().fg(Color::Yellow));
        let plain = strip_ansi(&c.ansi_screen());
        // Styled trailing blanks still paint the background, so they are in
        // the ANSI stream; the trimmed lines match the goldens.
        let trimmed: Vec<&str> = plain.lines().map(|l| l.trim_end()).collect();
        assert_eq!(trimmed, vec!["hello", "warn"]);
        assert_eq!(strip_ansi(&c.ansi_line(1)), "warn");
    }
}
