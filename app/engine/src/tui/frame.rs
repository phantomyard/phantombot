//! The window frame: a one-row header bar, the body, a reserved notice row
//! and a one-row footer bar (`src/tui/components/Frame.tsx`, bare variant).
//!
//! Ink's bare frame draws no border: the header is the title bar and the
//! footer is the key-hint bar. The notice row is always reserved (blank when
//! empty) so an arriving notice never shifts the layout.

use super::canvas::Canvas;
use super::layout::truncate;

/// One key hint in the footer bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterKey {
    pub icon: Option<&'static str>,
    pub key: &'static str,
    pub label: &'static str,
}

/// What the frame draws around a screen.
#[derive(Debug, Clone)]
pub struct FrameSpec<'a> {
    pub title: &'a [&'a str],
    pub status: Option<String>,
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

/// Paint the frame chrome on `canvas` and return the body rectangle.
///
/// `rows` is the terminal height; the root paints `rows - 1` (one window row
/// stays unpainted, see `renderRows` in `src/tui/terminal.ts`).
pub fn draw_frame(canvas: &mut Canvas, rows: usize, spec: &FrameSpec, version: &str) -> Body {
    let cols = canvas.cols();
    let root_rows = rows.saturating_sub(1).max(1);
    let content_width = cols.saturating_sub(2);

    // Header bar (row 0): product, version and crumbs on the left; the status
    // right-aligned against the right padding.
    let mut head = format!("phantombot v{version}");
    let crumbs: Vec<&str> = spec
        .title
        .iter()
        .copied()
        .filter(|c| *c != "phantombot")
        .collect();
    if !crumbs.is_empty() {
        head.push_str(&format!(" ▸ {}", crumbs.join(" ▸ ")));
    }
    canvas.put(1, 0, &truncate(&head, content_width));
    if let Some(status) = &spec.status {
        let text = format!(" {status}");
        let len = text.chars().count();
        let x = cols.saturating_sub(1 + len).max(1);
        canvas.put(x, 0, &truncate(&text, content_width));
    }

    // Footer bar on the root's last row.
    if !spec.footer.is_empty() {
        let mut line = String::new();
        for f in spec.footer {
            if let Some(icon) = f.icon {
                line.push_str(icon);
                line.push(' ');
            }
            line.push_str(f.key);
            line.push(' ');
            line.push_str(f.label);
            line.push(' ');
        }
        canvas.put(1, root_rows - 1, &truncate(&line, content_width));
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

/// Paint a footer bar from a line the screen assembled itself.
///
/// The static [`FooterKey`] hints only fit text known at compile time; a
/// screen whose hints show LIVE values (the System log pane prints the
/// current source, type, persona, time and scroll state) builds the same
/// `icon key label` string at run time and paints it here — same row, same
/// padding, same clip as `draw_frame`'s bar.
pub fn draw_footer_text(canvas: &mut Canvas, rows: usize, line: &str) {
    let cols = canvas.cols();
    let root_rows = rows.saturating_sub(1).max(1);
    let content_width = cols.saturating_sub(2);
    canvas.put(1, root_rows - 1, &truncate(line, content_width));
}

/// Paint a full-width horizontal rule on the body row `y`.
pub fn rule(canvas: &mut Canvas, body: &Body, y: usize) {
    let dashes: String = std::iter::repeat_n('─', body.width).collect();
    canvas.put(body.left, y, &dashes);
}
