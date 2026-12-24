//! Colours and glyphs, in one place (`src/tui/theme.ts`).
//!
//! The frame goldens strip ANSI, so the Rust TUI carries the glyphs and the
//! text helpers now; the colour/style layer attaches to the same constants.

use super::canvas::{Color, Style};

/// Status and selection glyphs (`glyph` in `src/tui/theme.ts`).
pub const GLYPH_UP: &str = "●";
pub const GLYPH_DOWN: &str = "○";
pub const GLYPH_OK: &str = "✓";
pub const GLYPH_BAD: &str = "✗";
pub const GLYPH_WARN: &str = "⚠";
pub const GLYPH_SELECTED: &str = "▸";
pub const GLYPH_BULLET: &str = "·";

/// Footer badges: one glyph per ACTION, not per key.
pub const BADGE_SEND: &str = "➤";
pub const BADGE_SAVE: &str = "✓";
pub const BADGE_BACK: &str = "←";
pub const BADGE_OPEN: &str = "⏎";
pub const BADGE_CHAT: &str = "✉";
pub const BADGE_NEW: &str = "+";
pub const BADGE_LOGS: &str = "▤";
pub const BADGE_DOCTOR: &str = "✚";
pub const BADGE_SETTINGS: &str = "⚙";
pub const BADGE_SCROLL: &str = "↕";
pub const BADGE_RUN: &str = "▶";
pub const BADGE_UNSET: &str = "✗";
pub const BADGE_MOVE: &str = "⇅";
pub const BADGE_HISTORY: &str = "⇅";
pub const BADGE_CHANGE: &str = "⇄";
pub const BADGE_PHANTOMS: &str = "◈";
pub const BADGE_EDIT: &str = "✎";
pub const BADGE_TEST: &str = "◉";
pub const BADGE_CONTINUE: &str = "→";
pub const BADGE_QUIT: &str = "✖";
pub const BADGE_BACKGROUND: &str = "⇥";
pub const BADGE_CANCEL: &str = "✗";

/// The `theme` palette in `src/tui/theme.ts`, mirrored onto [`Style`].
///
/// The bar is a filled box: its background is painted across the bar row, and
/// its text is DARK (never `dim`) because the bar is light grey.
pub const COLOR_ACCENT: Color = Color::Cyan;
pub const COLOR_DIM: Color = Color::Gray;
pub const COLOR_OK: Color = Color::Green;
pub const COLOR_WARN: Color = Color::Yellow;
pub const COLOR_BAD: Color = Color::Red;
pub const COLOR_SELECTION: Color = Color::BlueBright;
pub const COLOR_BAR_BG: Color = Color::BlackBright;
pub const COLOR_BAR_FG: Color = Color::Black;
pub const COLOR_BAR_ACCENT: Color = Color::Blue;
pub const COLOR_BAR_DIM: Color = Color::Black;

/// `theme.accent` — cyan.
pub fn accent_style() -> Style {
    Style::new().fg(COLOR_ACCENT)
}

/// `theme.dim` — gray.
pub fn dim_style() -> Style {
    Style::new().fg(COLOR_DIM)
}

/// `theme.ok` — green.
pub fn ok_style() -> Style {
    Style::new().fg(COLOR_OK)
}

/// `theme.warn` — yellow.
pub fn warn_style() -> Style {
    Style::new().fg(COLOR_WARN)
}

/// `theme.bad` — red.
pub fn bad_style() -> Style {
    Style::new().fg(COLOR_BAD)
}

/// The selected-row fill of a [`Selectable`] row (`Selectable.tsx`:
/// `backgroundColor={selected ? "blackBright" : undefined}`). It is the
/// component's own `blackBright`, NOT `theme.selection`, which nothing in the
/// TS uses.
pub const COLOR_ROW: Color = Color::BlackBright;

/// `white` — chalk's plain white (SGR 37), the unselected row label and the
/// hint on a selected row.
pub fn white_style() -> Style {
    Style::new().fg(Color::White)
}

/// The `Selectable` pointer cell: accent and bold on the selected row, gray
/// otherwise (`color={selected ? theme.accent : "gray"} bold={selected}`).
pub fn selectable_pointer_style(selected: bool) -> Style {
    if selected {
        accent_style().bold()
    } else {
        Style::new().fg(Color::Gray)
    }
}

/// A `Selectable` row label: bold `whiteBright` when the row is current, plain
/// `white` otherwise (`color={selected ? "whiteBright" : "white"}`).
pub fn row_label_style(selected: bool) -> Style {
    if selected {
        Style::new().fg(Color::WhiteBright).bold()
    } else {
        white_style()
    }
}

/// `theme.selection` — the selected row's bright-blue background.
pub fn selection_style() -> Style {
    Style::new().bg(COLOR_SELECTION)
}

/// The header/footer bar fill: light-grey background, black text
/// (`theme.ts` `bar: { bg: "blackBright", fg: "black" }`, so this equals
/// [`bar_dim_style`]: `bar.dim` is also `"black"` in `theme.ts`).
pub fn bar_style() -> Style {
    Style::new().bg(COLOR_BAR_BG).fg(COLOR_BAR_FG)
}

/// `theme.bar.accent` — blue text on the bar.
pub fn bar_accent_style() -> Style {
    Style::new().bg(COLOR_BAR_BG).fg(COLOR_BAR_ACCENT)
}

/// `theme.bar.dim` — black text on the bar (still readable on the grey fill).
pub fn bar_dim_style() -> Style {
    Style::new().bg(COLOR_BAR_BG).fg(COLOR_BAR_DIM)
}

/// A loud status on the bar (`Frame.tsx`: `color={props.statusColor ??
/// theme.bar.dim}`): the override colour keeps the bar fill underneath it.
pub fn bar_status_style(color: Color) -> Style {
    Style::new().bg(COLOR_BAR_BG).fg(color)
}

/// `14s`, `2m 05s` — a tool call's duration (`humanDuration` in theme.ts).
pub fn human_duration(ms: f64) -> String {
    let s = (ms / 1000.0).round() as i64;
    if s < 60 {
        return format!("{s}s");
    }
    let m = s / 60;
    format!("{m}m {:02}s", s % 60)
}

/// `1,234`, or `—` when the number is unknown (`humanCount`).
pub fn human_count(n: Option<u64>) -> String {
    let Some(value) = n else {
        return "—".to_string();
    };
    let digits = value.to_string();
    let len = digits.chars().count();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `42 MB`, `1.2 GB`, or `—` when the number is unknown (`humanBytes`).
pub fn human_bytes(n: Option<u64>) -> String {
    let Some(bytes) = n else {
        return "—".to_string();
    };
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut i = 0usize;
    while value >= 1024.0 && i < units.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    if value < 10.0 && i > 0 {
        format!("{:.1} {}", value, units[i])
    } else {
        format!("{} {}", value.round() as i64, units[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_mirrors_theme_ts() {
        assert_eq!(accent_style().sgr(), "\x1b[0;36m");
        assert_eq!(dim_style().sgr(), "\x1b[0;90m");
        assert_eq!(ok_style().sgr(), "\x1b[0;32m");
        assert_eq!(warn_style().sgr(), "\x1b[0;33m");
        assert_eq!(bad_style().sgr(), "\x1b[0;31m");
        assert_eq!(selection_style().sgr(), "\x1b[0;104m");
        assert_eq!(bar_style().sgr(), "\x1b[0;30;100m");
        assert_eq!(bar_accent_style().sgr(), "\x1b[0;34;100m");
        assert_eq!(bar_dim_style().sgr(), "\x1b[0;30;100m");
    }

    #[test]
    fn human_duration_matches_ts() {
        assert_eq!(human_duration(14_000.0), "14s");
        assert_eq!(human_duration(1_400.0), "1s");
        assert_eq!(human_duration(2_500.0), "3s");
        assert_eq!(human_duration(125_000.0), "2m 05s");
        assert_eq!(human_duration(60_000.0), "1m 00s");
    }

    #[test]
    fn human_count_matches_ts() {
        assert_eq!(human_count(Some(1_234)), "1,234");
        assert_eq!(human_count(Some(5_678)), "5,678");
        assert_eq!(human_count(Some(999)), "999");
        assert_eq!(human_count(Some(1_000_000)), "1,000,000");
        assert_eq!(human_count(None), "—");
    }

    #[test]
    fn human_bytes_matches_ts() {
        assert_eq!(human_bytes(Some(212_992)), "208 KB");
        assert_eq!(human_bytes(Some(1024)), "1.0 KB");
        assert_eq!(human_bytes(Some(512)), "512 B");
        assert_eq!(human_bytes(Some(10 * 1024 * 1024)), "10 MB");
        assert_eq!(human_bytes(Some(1_509_949)), "1.4 MB");
        assert_eq!(human_bytes(None), "—");
    }
}
