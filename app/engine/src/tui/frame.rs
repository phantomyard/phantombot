//! The window frame: a one-row header bar, the body, a reserved notice row
//! and a one-row footer bar (`src/tui/components/Frame.tsx`, bare variant).
//!
//! Ink's bare frame draws no border: the header is the title bar and the
//! footer is the key-hint bar. The notice row is always reserved (blank when
//! empty) so an arriving notice never shifts the layout.
//!
//! Both bars are painted as filled boxes: the bar background runs edge to edge
//! across the whole row, and the text carries the bar palette (`theme.bar`:
//! the accent on `phantombot`, the black dim on version/labels, the fg on the
//! crumbs).

use super::canvas::{Canvas, Color, Style};
use super::layout::truncate;
use super::theme::{bar_accent_style, bar_dim_style, bar_status_style, bar_style, dim_style};

/// One key hint in the footer bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterKey {
    pub icon: Option<&'static str>,
    pub key: &'static str,
    pub label: &'static str,
}

/// One styled run of a footer bar a screen assembles at run time: icons and
/// labels carry the bar dim, keys the bar accent bold (`Frame.tsx`'s footer
/// `<Text>` nodes).
#[derive(Debug, Clone)]
pub struct FooterSpan {
    pub text: String,
    pub style: Style,
}

impl FooterSpan {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        FooterSpan {
            text: text.into(),
            style,
        }
    }
}

/// What the frame draws around a screen.
#[derive(Debug, Clone)]
pub struct FrameSpec<'a> {
    pub title: &'a [&'a str],
    pub status: Option<String>,
    /// Override the status colour — reserved for loud states (the chat
    /// banner's red `autostart: off`, the brain test's green pass / red
    /// failure). Everything else keeps the dim bar treatment.
    pub status_color: Option<Color>,
    pub footer: &'a [FooterKey],
}

/// The body box a screen draws into, in canvas coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Body {
    /// Left column (the bare frame pads its body by one column).
    pub left: usize,
    /// Body width in columns.
    pub width: usize,
    /// First row below the body's top margin.
    pub top: usize,
    /// One past the last row the body may draw on.
    pub bottom: usize,
}

/// Rows the frame itself consumes on top of a screen's own chrome: the bare
/// frame's reserved notice row (`frameChromeRows`).
pub const FRAME_CHROME_ROWS: usize = 1;

/// Paint one bar row piece by piece, clipped at `end` (one past the last
/// column the bar text may use).
struct BarWriter<'a> {
    canvas: &'a mut Canvas,
    x: usize,
    end: usize,
}

impl BarWriter<'_> {
    fn push(&mut self, y: usize, text: &str, style: Style) {
        for ch in text.chars() {
            if self.x >= self.end {
                break;
            }
            let mut buf = [0u8; 4];
            self.canvas
                .put_styled(self.x, y, ch.encode_utf8(&mut buf), style);
            self.x += 1;
        }
    }
}

/// Paint the frame chrome on `canvas` and return the body rectangle.
///
/// `rows` is the terminal height; the root paints `rows - 1` (one window row
/// stays unpainted, see `renderRows` in `src/tui/terminal.ts`).
pub fn draw_frame(canvas: &mut Canvas, rows: usize, spec: &FrameSpec, version: &str) -> Body {
    let cols = canvas.cols();
    let root_rows = rows.saturating_sub(1).max(1);
    let content_width = cols.saturating_sub(2);

    // Header bar (row 0): filled across the window; product, version and
    // crumbs on the left, the status right-aligned against the right padding.
    canvas.paint(0, 0, cols, bar_style());
    let crumbs: Vec<&str> = spec
        .title
        .iter()
        .copied()
        .filter(|c| *c != "phantombot")
        .collect();
    {
        let mut bar = BarWriter {
            canvas: &mut *canvas,
            x: 1,
            end: 1 + content_width,
        };
        bar.push(0, "phantombot", bar_accent_style().bold());
        bar.push(0, &format!(" v{version}"), bar_dim_style());
        if !crumbs.is_empty() {
            bar.push(0, &format!(" ▸ {}", crumbs.join(" ▸ ")), bar_style());
        }
    }
    if let Some(status) = &spec.status {
        let text = truncate(&format!(" {status}"), content_width);
        let len = text.chars().count();
        let x = cols.saturating_sub(1 + len).max(1);
        let mut status_bar = BarWriter {
            canvas: &mut *canvas,
            x,
            end: 1 + content_width,
        };
        let style = match spec.status_color {
            Some(color) => bar_status_style(color),
            None => bar_dim_style(),
        };
        status_bar.push(0, &text, style);
    }

    // Footer bar on the root's last row: same fill, one hint per `FooterKey`
    // (icon in the bar dim, key in the bar accent bold, label in the dim).
    if !spec.footer.is_empty() {
        let y = root_rows - 1;
        canvas.paint(0, y, cols, bar_style());
        let mut footer = BarWriter {
            canvas,
            x: 1,
            end: 1 + content_width,
        };
        for f in spec.footer {
            if let Some(icon) = f.icon {
                footer.push(y, &format!("{icon} "), bar_dim_style());
            }
            footer.push(y, f.key, bar_accent_style().bold());
            footer.push(y, &format!(" {} ", f.label), bar_dim_style());
        }
    }

    // Body rows: 1..root_rows-2 — the reserved notice row sits at
    // root_rows-2 and the footer at root_rows-1. The Frame body's marginTop
    // pushes the screen's content down one more row.
    let bottom = root_rows.saturating_sub(2).max(2);
    Body {
        left: 1,
        width: content_width,
        top: 2,
        bottom,
    }
}

/// Paint a footer bar from styled runs the screen assembled itself.
///
/// The static [`FooterKey`] hints only fit text known at compile time; a
/// screen whose hints show LIVE values (the System log pane prints the
/// current source, type, persona, time and scroll state) builds the same
/// `icon key label` run at run time and paints it here — same row, same
/// padding, same clip, same bar fill, same per-piece styles as `draw_frame`'s
/// bar (`Frame.tsx`: icon bar dim, key bar accent bold, label bar dim).
pub fn draw_footer_spans(canvas: &mut Canvas, rows: usize, spans: &[FooterSpan]) {
    let cols = canvas.cols();
    let root_rows = rows.saturating_sub(1).max(1);
    let content_width = cols.saturating_sub(2);
    let y = root_rows - 1;
    canvas.paint(0, y, cols, bar_style());
    let mut footer = BarWriter {
        canvas,
        x: 1,
        end: 1 + content_width,
    };
    for span in spans {
        footer.push(y, &span.text, span.style);
    }
}

/// Paint a full-width horizontal rule on the body row `y`, in `theme.dim`
/// (`Rule` in `Frame.tsx`: `borderColor={theme.dim}`).
pub fn rule(canvas: &mut Canvas, body: &Body, y: usize) {
    let dashes: String = std::iter::repeat_n('─', body.width).collect();
    canvas.put_styled(body.left, y, &dashes, dim_style());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::canvas::strip_ansi;

    fn spec() -> FrameSpec<'static> {
        FrameSpec {
            title: &["phantombot", "robbie", "memory"],
            status: Some("ready".to_string()),
            status_color: None,
            footer: &[
                FooterKey {
                    icon: Some("✓"),
                    key: "ctrl+s",
                    label: "Save",
                },
                FooterKey {
                    icon: Some("←"),
                    key: "esc",
                    label: "Back",
                },
            ],
        }
    }

    #[test]
    fn the_bars_paint_their_background_edge_to_edge() {
        let mut canvas = Canvas::new(60, 10);
        draw_frame(&mut canvas, 10, &spec(), "1.1.0");
        // Row 0 and the footer row are filled across the whole window.
        for y in [0usize, 8usize] {
            let plain = strip_ansi(&canvas.ansi_line(y));
            assert_eq!(plain.chars().count(), 60);
            assert!(plain.trim_end().chars().count() <= 60);
        }
        // The body rows stay unpainted.
        assert!(!canvas.ansi_line(3).contains('\x1b'));
    }

    #[test]
    fn header_carries_the_bar_palette() {
        let mut canvas = Canvas::new(60, 10);
        draw_frame(&mut canvas, 10, &spec(), "1.1.0");
        let line = canvas.ansi_line(0);
        // `phantombot` is the bar accent (blue), bold, on the grey fill.
        assert!(line.contains("\x1b[0;1;34;100mphantombot"));
        // Version and crumbs follow on the fill; version is the bar dim.
        assert!(line.contains("\x1b[0;30;100m v1.1.0"));
        assert!(line.contains(" ▸ robbie ▸ memory"));
        // Status sits right-aligned against the right padding, still filled.
        assert!(strip_ansi(&line).trim_end().ends_with(" ready"));
        assert!(line.ends_with(" \x1b[0m"));
    }

    #[test]
    fn footer_keys_use_the_accent_and_icons_the_bar_dim() {
        let mut canvas = Canvas::new(60, 10);
        draw_frame(&mut canvas, 10, &spec(), "1.1.0");
        let line = canvas.ansi_line(8);
        // The fill is already the icon's bar dim, so the icon runs straight
        // into the accent key and back to the dim label.
        assert!(line.contains("✓ \x1b[0;1;34;100mctrl+s\x1b[0;30;100m Save "));
        assert!(line.contains("← \x1b[0;1;34;100mesc\x1b[0;30;100m Back "));
    }

    #[test]
    fn the_plain_screen_is_unchanged_by_the_styling() {
        let mut canvas = Canvas::new(60, 10);
        draw_frame(&mut canvas, 10, &spec(), "1.1.0");
        let head = strip_ansi(&canvas.ansi_line(0));
        assert!(head.starts_with(" phantombot v1.1.0 ▸ robbie ▸ memory"));
        assert!(head.trim_end().ends_with(" ready"));
        assert_eq!(canvas.line(8), " ✓ ctrl+s Save ← esc Back");
    }

    #[test]
    fn a_status_colour_override_paints_the_status_on_the_bar_fill() {
        let mut canvas = Canvas::new(60, 10);
        let loud = FrameSpec {
            title: &["phantombot", "robbie"],
            status: Some("channel: stable · autostart: off".to_string()),
            status_color: Some(Color::Red),
            footer: &[],
        };
        draw_frame(&mut canvas, 10, &loud, "1.1.0");
        let line = canvas.ansi_line(0);
        // The override keeps the bar fill and swaps only the text colour: red
        // 31 instead of the bar's black 30.
        assert!(line.contains("\x1b[0;31;100m channel: stable · autostart: off\x1b[0;30;100m "));
        // The title side still carries the bar palette.
        assert!(line.contains("\x1b[0;1;34;100mphantombot"));
    }

    #[test]
    fn the_rule_is_drawn_in_the_dim_colour() {
        let mut canvas = Canvas::new(40, 6);
        let body = draw_frame(&mut canvas, 6, &spec(), "1.1.0");
        rule(&mut canvas, &body, 3);
        let dashes = "─".repeat(body.width);
        assert_eq!(canvas.ansi_line(3), format!(" \x1b[0;90m{dashes}\x1b[0m"));
        // The plain row is unchanged by the styling.
        assert_eq!(canvas.line(3), format!(" {dashes}"));
    }

    #[test]
    fn a_dynamic_footer_gets_the_same_fill_and_styles() {
        let mut canvas = Canvas::new(30, 10);
        draw_footer_spans(
            &mut canvas,
            10,
            &[
                FooterSpan::new("⏎ ", bar_dim_style()),
                FooterSpan::new("/", bar_accent_style().bold()),
                FooterSpan::new(" Search", bar_dim_style()),
            ],
        );
        let line = canvas.ansi_line(8);
        assert!(line.contains("\x1b[0;30;100m ⏎ "), "{line:?}");
        assert!(line.contains("\x1b[0;1;34;100m/"), "{line:?}");
        assert!(line.contains("\x1b[0;30;100m Search"), "{line:?}");
        assert_eq!(strip_ansi(&line).chars().count(), 30);
    }
}
