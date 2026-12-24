//! Screen — the New Persona menu (`src/tui/screens/NewPersona.tsx`), R8.
//!
//! The front door for everything that adds a phantom: Create, Import from
//! OpenClaw, Restore from the archive. The archive count is read when the
//! screen opens (`…` until it lands), and the menu row carries it as a hint.
//! Rendered as text into a [`Canvas`]; the golden
//! `app/tui-frames/new-persona.txt` (100x40) is the contract.

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::system::wrap_words;
use super::theme::*;

/// The three routes, in the order the menu lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewPersonaRoute {
    Create,
    Import,
    Restore,
}

pub const ROUTES: [NewPersonaRoute; 3] = [
    NewPersonaRoute::Create,
    NewPersonaRoute::Import,
    NewPersonaRoute::Restore,
];

/// `useInput` key class for this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewPersonaKey {
    Escape,
    UpArrow,
    DownArrow,
    Return,
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewPersonaAction {
    Back,
    /// Move the cursor to this index (the screen owns `cursor`).
    Cursor(usize),
    Route(NewPersonaRoute),
}

/// Apply one keypress exactly as `NewPersona.tsx`'s `useInput` does.
pub fn apply_key(key: NewPersonaKey, cursor: usize) -> Option<NewPersonaAction> {
    let at = cursor.min(ROUTES.len() - 1);
    match key {
        NewPersonaKey::Escape => Some(NewPersonaAction::Back),
        NewPersonaKey::UpArrow => Some(NewPersonaAction::Cursor(at.saturating_sub(1))),
        NewPersonaKey::DownArrow => Some(NewPersonaAction::Cursor((at + 1).min(ROUTES.len() - 1))),
        NewPersonaKey::Return => Some(NewPersonaAction::Route(ROUTES[at])),
        NewPersonaKey::Other => None,
    }
}

const FOOTER: [FooterKey; 3] = [
    FooterKey {
        icon: Some(BADGE_MOVE),
        key: "↑↓",
        label: "Select",
    },
    FooterKey {
        icon: Some(BADGE_OPEN),
        key: "↵",
        label: "Continue",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

const HINT: &str =
    "A new or imported phantom opens straight into its Configure screen — the brain is what makes it ready.";

/// The row's two spans: the primary label, then the nested hint `<Text>`
/// carries (`theme.accent` when the row is selected, `theme.dim` otherwise;
/// the hint inherits the parent's `bold`). `Create` has no hint.
pub fn route_spans(
    route: NewPersonaRoute,
    archive_count: Option<usize>,
) -> (String, Option<String>) {
    match route {
        NewPersonaRoute::Create => ("Create a new persona".to_string(), None),
        NewPersonaRoute::Import => (
            "Import from OpenClaw ".to_string(),
            Some("(an existing OpenClaw agent directory)".to_string()),
        ),
        NewPersonaRoute::Restore => {
            let count = match archive_count {
                None => "…".to_string(),
                Some(n) => n.to_string(),
            };
            (
                "Restore an archived persona ".to_string(),
                Some(format!("({count} available)")),
            )
        }
    }
}

/// The row label: the primary text plus the dim parenthetical hint.
pub fn route_label(route: NewPersonaRoute, archive_count: Option<usize>) -> String {
    let (label, hint) = route_spans(route, archive_count);
    match hint {
        Some(hint) => format!("{label}{hint}"),
        None => label,
    }
}

/// Render the New Persona menu into a fresh `cols` x `rows` canvas.
pub fn render_new_persona(
    cursor: usize,
    archive_count: Option<usize>,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", "new"],
        status: None,
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let at = cursor.min(ROUTES.len() - 1);
    let mut y = body.top;

    // "What do you want to do?" — `<Text bold>` — with marginBottom 1.
    canvas.put_styled(left, y, "What do you want to do?", Style::new().bold());
    y += 2;

    // The three routes: a Selectable is pointer + space, so the label starts
    // two columns in. Its nested hint is accent on the selected row and dim
    // otherwise (Ink keeps the parent's bold active across the nested Text).
    for (i, route) in ROUTES.iter().enumerate() {
        let selected = i == at;
        canvas.put_styled(
            left,
            y,
            if selected { GLYPH_SELECTED } else { " " },
            selectable_pointer_style(selected),
        );
        let (label, hint) = route_spans(*route, archive_count);
        canvas.put_styled(left + 2, y, &label, row_label_style(selected));
        let mut content_width = label.chars().count();
        if let Some(hint) = &hint {
            let hint_style = if selected {
                accent_style().bold()
            } else {
                dim_style()
            };
            canvas.put_styled(left + 2 + content_width, y, hint, hint_style);
            content_width += hint.chars().count();
        }
        // The Selectable Box carries `backgroundColor` without `fullWidth`, so
        // the fill spans [pointer][space][content][paddingRight 1].
        if selected {
            canvas.paint_bg(left, y, 2 + content_width + 1, COLOR_ROW);
        }
        y += 1;
    }

    // marginTop 1, then the dim paragraph wrapped at the body width.
    y += 1;
    for line in wrap_words(HINT, width) {
        if y >= body.bottom {
            break;
        }
        canvas.put_styled(left, y, &line, dim_style());
        y += 1;
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const VERSION: &str = "0.1.0-dev";

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_persona_frame_matches_the_ink_golden() {
        let canvas = render_new_persona(0, Some(0), VERSION, 100, 40);
        let want: Vec<String> = golden("new-persona")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn archive_count_is_a_placeholder_until_it_lands() {
        assert_eq!(
            route_label(NewPersonaRoute::Restore, None),
            "Restore an archived persona (… available)"
        );
        assert_eq!(
            route_label(NewPersonaRoute::Restore, Some(2)),
            "Restore an archived persona (2 available)"
        );
        assert_eq!(
            route_label(NewPersonaRoute::Create, None),
            "Create a new persona"
        );
    }

    #[test]
    fn moving_the_cursor_moves_the_selected_glyph() {
        let canvas = render_new_persona(2, Some(0), VERSION, 100, 40);
        let rows: Vec<String> = (0..40).map(|y| canvas.line(y)).collect();
        assert!(!rows[4].starts_with(" ▸"));
        assert!(!rows[5].starts_with(" ▸"));
        assert!(rows[6].starts_with(" ▸"));
    }

    #[test]
    fn the_ansi_frame_styles_the_new_persona_menu() {
        // Cursor on Create: the heading is bold, the selected row is the
        // blackBright fill (sized to the Selectable box: pointer + space +
        // label + paddingRight 1), the pointer accent-bold, the label bold
        // whiteBright; the unselected rows are white labels with dim hints.
        let canvas = render_new_persona(0, Some(0), VERSION, 100, 40);
        assert_eq!(
            canvas.ansi_line(2),
            " \x1b[0;1mWhat do you want to do?\x1b[0m"
        );
        let selected = canvas.ansi_line(4);
        assert!(selected.contains("\x1b[0;1;36;100m▸"));
        assert!(selected.contains("\x1b[0;1;97;100mCreate a new persona"));
        // The fill stops after the padding cell, not the whole body width.
        assert!(selected.ends_with("\x1b[0;100m \x1b[0m"));
        assert_eq!(
            crate::tui::canvas::strip_ansi(&selected).trim_end(),
            canvas.line(4)
        );
        let import = canvas.ansi_line(5);
        assert!(import.contains("\x1b[0;37mImport from OpenClaw "));
        assert!(import.contains("\x1b[0;90m(an existing OpenClaw agent directory)"));
        assert!(!import.contains("100m"));
        let restore = canvas.ansi_line(6);
        assert!(restore.contains("\x1b[0;37mRestore an archived persona "));
        assert!(restore.contains("\x1b[0;90m(0 available)"));
        // The closing hint paragraph is dim.
        assert!(canvas
            .ansi_line(8)
            .contains("\x1b[0;90mA new or imported phantom"));

        // Cursor on Restore: the nested hint is accent + bold on the fill
        // (Ink keeps the parent's bold across the nested Text), and the
        // unselected Create row carries the plain white label.
        let canvas = render_new_persona(2, Some(2), VERSION, 100, 40);
        let create = canvas.ansi_line(4);
        assert!(create.contains("\x1b[0;37mCreate a new persona"));
        assert!(!create.contains("100m"));
        let restore = canvas.ansi_line(6);
        assert!(restore.contains("\x1b[0;1;36;100m▸"));
        assert!(restore.contains("\x1b[0;1;97;100mRestore an archived persona "));
        assert!(restore.contains("\x1b[0;1;36;100m(2 available)"));
        assert!(restore.ends_with("\x1b[0;100m \x1b[0m"));
    }

    #[test]
    fn keys_map_to_actions_like_the_screen() {
        assert_eq!(
            apply_key(NewPersonaKey::Escape, 1),
            Some(NewPersonaAction::Back)
        );
        assert_eq!(
            apply_key(NewPersonaKey::UpArrow, 0),
            Some(NewPersonaAction::Cursor(0))
        );
        assert_eq!(
            apply_key(NewPersonaKey::UpArrow, 2),
            Some(NewPersonaAction::Cursor(1))
        );
        assert_eq!(
            apply_key(NewPersonaKey::DownArrow, 0),
            Some(NewPersonaAction::Cursor(1))
        );
        assert_eq!(
            apply_key(NewPersonaKey::DownArrow, 2),
            Some(NewPersonaAction::Cursor(2))
        );
        assert_eq!(
            apply_key(NewPersonaKey::Return, 0),
            Some(NewPersonaAction::Route(NewPersonaRoute::Create))
        );
        assert_eq!(
            apply_key(NewPersonaKey::Return, 1),
            Some(NewPersonaAction::Route(NewPersonaRoute::Import))
        );
        assert_eq!(
            apply_key(NewPersonaKey::Return, 2),
            Some(NewPersonaAction::Route(NewPersonaRoute::Restore))
        );
        assert_eq!(apply_key(NewPersonaKey::Other, 0), None);
        // An out-of-range cursor is clamped, matching the screen's guard.
        assert_eq!(
            apply_key(NewPersonaKey::Return, 9),
            Some(NewPersonaAction::Route(NewPersonaRoute::Restore))
        );
    }
}
