//! Screen — the list picker (`src/tui/screens/Choose.tsx`), R8.
//!
//! The one question shape the app asks whenever a setting is a choice: the
//! identity file picker, the first-run Create/Import pick and the brain pick
//! all render here. A title, an optional description (plain dim text or styled
//! guidance blocks) and a cursor over the options; `esc` answers `undefined`
//! and the caller decides that it means "did nothing". The golden frames
//! `app/tui-frames/first-run-choose.txt` and
//! `app/tui-frames/identity-choose.txt` (100x40) are the contract.

use super::ask::{draw_description, AskDescription};
use super::canvas::{Canvas, Color, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::markdown;
use super::theme::*;

/// One option row: the stored value, its label and an optional dim hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

/// The question: title, options, the value the cursor starts on and an
/// optional sentence explaining what the choice means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChooseRequest {
    pub title: String,
    pub options: Vec<ChooseOption>,
    /// Current value — the cursor starts here and the row carries `(current)`.
    pub initial: Option<String>,
    /// `Choose.tsx`'s description slot: a plain string draws dim, a component
    /// description (the persona guidance blocks) draws its own styles.
    pub description: Option<AskDescription>,
}

impl ChooseRequest {
    /// The row the cursor opens on: the current value when it is listed,
    /// otherwise the first option.
    pub fn initial_cursor(&self) -> usize {
        match &self.initial {
            Some(initial) => self
                .options
                .iter()
                .position(|o| &o.value == initial)
                .unwrap_or(0),
            None => 0,
        }
    }
}

/// `useStableInput` key class for this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChooseKey {
    Escape,
    UpArrow,
    DownArrow,
    Return,
    CtrlQ,
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChooseAction {
    Back,
    Quit,
    /// Move the cursor to this index (the screen owns `cursor`).
    Cursor(usize),
    Answer(String),
}

/// Apply one keypress exactly as `Choose.tsx`'s `useStableInput` does.
///
/// `no_back` and `on_quit` are the screen props: a first step with no screen
/// behind it drops the `esc Back` footer entry and, when the caller passes
/// `on_quit`, binds ctrl+q to the app-wide quit.
pub fn apply_key(
    key: ChooseKey,
    cursor: usize,
    len: usize,
    no_back: bool,
    on_quit: bool,
    options: &[ChooseOption],
) -> Option<ChooseAction> {
    if no_back && on_quit && key == ChooseKey::CtrlQ {
        return Some(ChooseAction::Quit);
    }
    match key {
        ChooseKey::Escape => Some(ChooseAction::Back),
        ChooseKey::UpArrow => {
            let at = cursor.min(len.saturating_sub(1));
            Some(ChooseAction::Cursor(at.saturating_sub(1)))
        }
        ChooseKey::DownArrow => {
            let at = cursor.min(len.saturating_sub(1));
            let last = len.saturating_sub(1);
            Some(ChooseAction::Cursor((at + 1).min(last)))
        }
        ChooseKey::Return => {
            let picked = options.get(cursor.min(len.saturating_sub(1)));
            picked.cloned().map(|o| ChooseAction::Answer(o.value))
        }
        ChooseKey::CtrlQ | ChooseKey::Other => None,
    }
}

const FOOTER_SELECT: FooterKey = FooterKey {
    icon: Some(BADGE_MOVE),
    key: "↑↓",
    label: "Select",
};
const FOOTER_CONTINUE: FooterKey = FooterKey {
    icon: Some(BADGE_CONTINUE),
    key: "↵",
    label: "Continue",
};
const FOOTER_BACK: FooterKey = FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
};
const FOOTER_QUIT: FooterKey = FooterKey {
    icon: Some(BADGE_QUIT),
    key: "ctrl+q",
    label: "Quit",
};

/// Render the picker into a fresh `cols` x `rows` canvas.
///
/// Mirrors `Choose.tsx`: the title, the optional description wrapped at the
/// body width, then `marginTop 1` and the option rows with the selection
/// pointer, the `(current)` marker and the dim `(hint)`.
pub fn render_choose(
    request: &ChooseRequest,
    cursor: usize,
    no_back: bool,
    on_quit: bool,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let mut footer: Vec<FooterKey> = vec![FOOTER_SELECT, FOOTER_CONTINUE];
    if no_back {
        if on_quit {
            footer.push(FOOTER_QUIT);
        }
    } else {
        footer.push(FOOTER_BACK);
    }
    let spec = FrameSpec {
        title: &["configure", "choose"],
        status: None,
        status_color: None,
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // `<Text bold>{title}</Text>`
    canvas.put_styled(left, y, &request.title, Style::new().bold());
    y += 1;

    if let Some(description) = &request.description {
        y = draw_description(&mut canvas, left, y, width, body.bottom, description, false);
    }

    // marginTop 1 on the option list.
    y += 1;
    let current = request.initial.as_deref().filter(|s| !s.is_empty());
    for (i, option) in request.options.iter().enumerate() {
        if y >= body.bottom {
            break;
        }
        let selected = i == cursor;
        canvas.put_styled(
            left,
            y,
            if selected { GLYPH_SELECTED } else { " " },
            selectable_pointer_style(selected),
        );
        let mut x = left + 2;
        canvas.put_styled(x, y, &option.label, row_label_style(selected));
        x += markdown::text_width(&option.label);
        if current == Some(option.value.as_str()) {
            let marker = " (current)";
            canvas.put_styled(
                x,
                y,
                marker,
                if selected {
                    accent_style()
                } else {
                    dim_style()
                },
            );
            x += markdown::text_width(marker);
        }
        if let Some(hint) = &option.hint {
            // Box marginLeft 1 before the parenthesised hint — one column
            // between the label (or its current marker) and the border.
            x += 1;
            let text = format!("({hint})");
            canvas.put_styled(
                x,
                y,
                &text,
                if selected { white_style() } else { dim_style() },
            );
            x += markdown::text_width(&text);
        }
        if selected {
            // `Selectable`'s `blackBright` row fill spans the pointer, its
            // margin, the content and the box's paddingRight 1.
            canvas.paint_bg(left, y, x - left + 1, Color::BlackBright);
        }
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

    fn first_run_request() -> ChooseRequest {
        ChooseRequest {
            title: "New Persona".to_string(),
            description: Some(AskDescription::Plain(
                "Start a fresh phantom, or bring an existing OpenClaw agent across — its persona files, memory and knowledge base."
                    .to_string(),
            )),
            initial: Some("create".to_string()),
            options: vec![
                ChooseOption {
                    value: "create".to_string(),
                    label: "Create a new persona".to_string(),
                    hint: None,
                },
                ChooseOption {
                    value: "import".to_string(),
                    label: "Import from OpenClaw".to_string(),
                    hint: Some("an existing OpenClaw agent directory".to_string()),
                },
            ],
        }
    }

    fn identity_request() -> ChooseRequest {
        ChooseRequest {
            title: "Which file for alice?".to_string(),
            description: None,
            initial: None,
            options: vec![
                ChooseOption {
                    value: "SOUL.md".to_string(),
                    label: "SOUL.md".to_string(),
                    hint: None,
                },
                ChooseOption {
                    value: "IDENTITY.md".to_string(),
                    label: "IDENTITY.md".to_string(),
                    hint: None,
                },
                ChooseOption {
                    value: "AGENTS.md".to_string(),
                    label: "AGENTS.md".to_string(),
                    hint: None,
                },
            ],
        }
    }

    fn assert_matches_golden(canvas: Canvas, name: &str) {
        let want: Vec<String> = golden(name)
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded {name} frame"
            );
        }
    }

    #[test]
    fn first_run_frame_matches_the_ink_golden() {
        let req = first_run_request();
        let canvas = render_choose(&req, req.initial_cursor(), true, true, VERSION, 100, 40);
        assert_matches_golden(canvas, "first-run-choose");
    }

    #[test]
    fn the_ansi_frame_styles_the_choices_and_the_selected_row() {
        let req = first_run_request();
        let canvas = render_choose(&req, req.initial_cursor(), false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        // `<Text bold>{title}</Text>` and the dim description.
        assert!(ansi.contains("\x1b[0;1mNew Persona"));
        assert!(ansi.contains("\x1b[0;90mStart a fresh phantom, or bring an existing"));
        // The selected row: accent bold pointer on the `Selectable` fill, the
        // bold whiteBright label, the `(current)` marker in accent.
        let rows: Vec<String> = (0..40).map(|y| canvas.ansi_line(y)).collect();
        let selected = rows
            .iter()
            .find(|r| r.contains("Create a new persona"))
            .expect("the selected row is drawn");
        assert!(selected.contains("\x1b[0;1;36;100m▸"));
        assert!(selected.contains("\x1b[0;1;97;100mCreate a new persona"));
        assert!(selected.contains("\x1b[0;36;100m (current)"));
        // An unselected row is plain white with a dim hint off the fill.
        let other = rows
            .iter()
            .find(|r| r.contains("Import from OpenClaw"))
            .expect("the second row is drawn");
        assert!(other.contains("\x1b[0;37mImport from OpenClaw"));
        assert!(other.contains("\x1b[0;90m(an existing OpenClaw agent directory)"));
        for y in 0..40 {
            assert_eq!(
                crate::tui::canvas::strip_ansi(&canvas.ansi_line(y)).trim_end(),
                canvas.line(y),
                "row {y} changed text under the ANSI frame"
            );
        }
    }

    #[test]
    fn a_selected_row_hint_is_white_not_dim() {
        let req = first_run_request();
        // Cursor on the Import row: its hint turns white (not dim) and the
        // row fill spans the label, the margin and the hint.
        let canvas = render_choose(&req, 1, false, false, VERSION, 100, 40);
        let row = (0..40)
            .map(|y| canvas.ansi_line(y))
            .find(|r| r.contains("Import from OpenClaw"))
            .expect("the selected row is drawn");
        assert!(row.contains("\x1b[0;1;97;100mImport from OpenClaw"));
        assert!(row.contains("\x1b[0;37;100m(an existing OpenClaw agent directory)"));
    }

    #[test]
    fn identity_choose_frame_matches_the_ink_golden() {
        let req = identity_request();
        let canvas = render_choose(&req, req.initial_cursor(), false, false, VERSION, 100, 40);
        assert_matches_golden(canvas, "identity-choose");
    }

    #[test]
    fn missing_identity_file_carries_a_hint() {
        let mut req = identity_request();
        req.options[1].hint = Some("does not exist yet".to_string());
        let canvas = render_choose(&req, 1, false, false, VERSION, 100, 40);
        assert_eq!(
            canvas.line(5),
            " ▸ IDENTITY.md (does not exist yet)".trim_end()
        );
    }

    #[test]
    fn initial_cursor_lands_on_the_current_value() {
        let req = first_run_request();
        assert_eq!(req.initial_cursor(), 0);
        let mut req2 = req.clone();
        req2.initial = Some("import".to_string());
        assert_eq!(req2.initial_cursor(), 1);
        req2.initial = Some("gone".to_string());
        assert_eq!(req2.initial_cursor(), 0);
        let mut req3 = identity_request();
        req3.initial = Some("".to_string());
        assert_eq!(req3.initial_cursor(), 0);
    }

    #[test]
    fn empty_initial_draws_no_current_marker() {
        let mut req = identity_request();
        req.initial = Some(String::new());
        let canvas = render_choose(&req, 0, false, false, VERSION, 100, 40);
        assert!(!canvas.line(4).contains("(current)"));
    }

    #[test]
    fn keys_map_to_actions_like_the_screen() {
        let req = identity_request();
        let opts = &req.options;
        assert_eq!(
            apply_key(ChooseKey::Escape, 1, 3, false, false, opts),
            Some(ChooseAction::Back)
        );
        assert_eq!(
            apply_key(ChooseKey::UpArrow, 0, 3, false, false, opts),
            Some(ChooseAction::Cursor(0))
        );
        assert_eq!(
            apply_key(ChooseKey::UpArrow, 2, 3, false, false, opts),
            Some(ChooseAction::Cursor(1))
        );
        assert_eq!(
            apply_key(ChooseKey::DownArrow, 2, 3, false, false, opts),
            Some(ChooseAction::Cursor(2))
        );
        assert_eq!(
            apply_key(ChooseKey::Return, 1, 3, false, false, opts),
            Some(ChooseAction::Answer("IDENTITY.md".to_string()))
        );
        // ctrl+q quits only for a noBack flow with an onQuit handler.
        assert_eq!(
            apply_key(ChooseKey::CtrlQ, 0, 3, true, true, opts),
            Some(ChooseAction::Quit)
        );
        assert_eq!(apply_key(ChooseKey::CtrlQ, 0, 3, false, false, opts), None);
        assert_eq!(apply_key(ChooseKey::CtrlQ, 0, 3, true, false, opts), None);
        // An empty list has nothing to answer with.
        assert_eq!(apply_key(ChooseKey::Return, 0, 0, false, false, &[]), None);
    }

    #[test]
    fn wide_labels_advance_the_hint_by_columns() {
        let req = ChooseRequest {
            title: "Pick".to_string(),
            description: None,
            initial: Some("jp".to_string()),
            options: vec![ChooseOption {
                value: "jp".to_string(),
                label: "日本語".to_string(),
                hint: Some("hint".to_string()),
            }],
        };
        let canvas = render_choose(&req, 0, false, false, VERSION, 100, 40);
        assert_eq!(canvas.line(4).trim_end(), " ▸ 日本語    (current) (hint)");
    }
}
