//! How much window furniture the app draws around a screen
//! (`src/tui/chrome.ts`).
//!
//! `bare` is the default: one plain header line, the body, the footer, and
//! the reserved notice row. `boxed` keeps the old rounded border so the two
//! can be compared side by side without a rebuild:
//!
//! ```text
//! PHANTOMBOT_TUI_FRAME=boxed phantombot
//! ```
//!
//! Read through a function, never a module-level constant, so a test can set
//! the variable and re-render in the same process.

/// How much window furniture the frame draws around a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameVariant {
    Bare,
    Boxed,
}

/// `frameVariant(env)`: `boxed` only for the exact value, anything else bare.
pub fn frame_variant(env_value: Option<&str>) -> FrameVariant {
    if env_value == Some("boxed") {
        FrameVariant::Boxed
    } else {
        FrameVariant::Bare
    }
}

/// `frameVariant()` against this process's environment.
pub fn frame_variant_from_env() -> FrameVariant {
    frame_variant(std::env::var("PHANTOMBOT_TUI_FRAME").ok().as_deref())
}

/// Rows the frame itself consumes, on top of whatever a screen budgets for its
/// own header and footer.
///
/// The box spends two on its top and bottom border; the bare frame spends none,
/// because its header line replaces the border's title row rather than adding
/// to it. Both variants also spend one on the RESERVED notice slot above the
/// footer, always drawn so an arriving notice never shifts the layout.
pub fn frame_chrome_rows(variant: FrameVariant) -> usize {
    match variant {
        FrameVariant::Boxed => 3,
        FrameVariant::Bare => 1,
    }
}

/// Columns the frame itself consumes, on top of the terminal width: the border
/// costs two, and the body's `paddingX={1}` costs two more — on BOTH variants,
/// since the bare frame pads its body directly. Screens that do their own
/// width arithmetic (wrapping estimates) subtract this first.
pub fn frame_chrome_columns(variant: FrameVariant) -> usize {
    match variant {
        FrameVariant::Boxed => 4,
        FrameVariant::Bare => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_value_selects_the_boxed_frame() {
        assert_eq!(frame_variant(Some("boxed")), FrameVariant::Boxed);
        assert_eq!(frame_variant(Some("bare")), FrameVariant::Bare);
        assert_eq!(frame_variant(Some("BOXED")), FrameVariant::Bare);
        assert_eq!(frame_variant(Some("")), FrameVariant::Bare);
        assert_eq!(frame_variant(None), FrameVariant::Bare);
    }

    #[test]
    fn the_box_spends_two_more_rows_than_bare() {
        assert_eq!(frame_chrome_rows(FrameVariant::Bare), 1);
        assert_eq!(frame_chrome_rows(FrameVariant::Boxed), 3);
    }

    #[test]
    fn the_box_spends_two_more_columns_than_bare() {
        assert_eq!(frame_chrome_columns(FrameVariant::Bare), 2);
        assert_eq!(frame_chrome_columns(FrameVariant::Boxed), 4);
    }
}
